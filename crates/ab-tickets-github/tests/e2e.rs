//! End-to-end tests: the real `ab-tickets-github` binary, driven by core's
//! `TicketAdapterClient`, against an offline stateful GitHub mock on
//! `127.0.0.1`. `ab` strips inherited `AB_*` variables from adapter children,
//! so the mock base and token are injected through an `env` command wrapper.

#![cfg(unix)]

mod support;

use std::path::Path;
use std::process::Command;
use std::sync::MutexGuard;

use ab_ticket_protocol::{
    ERR_AUTH_OR_PERMISSION, ERR_INVALID_INPUT, ERR_NOT_FOUND, ERR_UNSUPPORTED_CAPABILITY,
    ERR_UPSTREAM_ERROR, TicketCreateParams, TicketListResult, TicketUpdateParams, WireTicket,
};
use autobuild::board::{CreateTicketOptions, UpdateTicketOptions};
use autobuild::config::Config;
use autobuild::service::Service;
use autobuild::tickets::adapter::{AdapterRpcError, TicketAdapterClient};
use serde_json::{Value, json};
use support::mock_github::{Ev, MockRepo, MockServer, local};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_ab-tickets-github");

struct E {
    server: MockServer,
    dir: TempDir,
    config: Config,
}

/// `env` arguments that clear proxies (the mock is loopback-only).
fn env_prefix(base: &str) -> Vec<String> {
    let mut cmd: Vec<String> = vec!["env".into()];
    for p in [
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "https_proxy",
        "http_proxy",
        "all_proxy",
    ] {
        cmd.push("-u".into());
        cmd.push(p.into());
    }
    cmd.push(format!("AB_GITHUB_API_BASE={base}"));
    cmd
}

fn setup_with(mock: MockRepo, f: impl FnOnce(&mut Config)) -> E {
    let server = MockServer::start(mock);
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config {
        base_branch: "main".into(),
        ..Config::default()
    };
    config.tickets.source = "github".into();
    let mut cmd = env_prefix(&server.base);
    cmd.push("GITHUB_TOKEN=test-token".into());
    cmd.push(BIN.into());
    config.tickets.command = Some(cmd);
    config.tickets.github.repo = Some("octo/widgets".into());
    f(&mut config);
    E {
        server,
        dir,
        config,
    }
}

fn setup(mock: MockRepo) -> E {
    setup_with(mock, |_| {})
}

impl E {
    fn client(&self) -> TicketAdapterClient {
        TicketAdapterClient::for_config(self.dir.path(), &self.config).unwrap()
    }

    fn mock(&self) -> MutexGuard<'_, MockRepo> {
        self.server.mock()
    }

    fn list(&self, status: Option<&str>, include_closed: bool) -> TicketListResult {
        self.client().list(status, include_closed).unwrap().value
    }

    fn statuses(&self, include_closed: bool) -> Vec<(String, String)> {
        self.list(None, include_closed)
            .tickets
            .into_iter()
            .map(|t| (t.id, t.status))
            .collect()
    }

    fn get(&self, id: &str) -> Option<WireTicket> {
        self.client().get(id).unwrap().value.ticket
    }

    fn get_status(&self, id: &str) -> String {
        self.get(id).expect("ticket").status
    }

    fn update(&self, p: TicketUpdateParams) -> anyhow::Result<WireTicket> {
        self.client().update(&p).map(|r| r.value.ticket)
    }

    fn create(&self, p: TicketCreateParams) -> anyhow::Result<WireTicket> {
        self.client().create(&p).map(|r| r.value.ticket)
    }

    fn writes(&self) -> usize {
        self.mock().writes().len()
    }

    fn patches(&self, n: u64) -> Vec<Value> {
        self.mock()
            .requests("PATCH", &format!("/issues/{n}"))
            .into_iter()
            .map(|l| l.body.unwrap_or(Value::Null))
            .collect()
    }
}

#[track_caller]
fn code(err: &anyhow::Error) -> i64 {
    err.chain()
        .find_map(|c| c.downcast_ref::<AdapterRpcError>())
        .map(|e| e.code)
        .unwrap_or_else(|| panic!("not an adapter RPC error: {err:#}"))
}

fn message(err: &anyhow::Error) -> String {
    err.chain()
        .find_map(|c| c.downcast_ref::<AdapterRpcError>())
        .map(|e| e.message.clone())
        .unwrap_or_default()
}

fn upd(id: &str) -> TicketUpdateParams {
    TicketUpdateParams {
        id: id.into(),
        ..TicketUpdateParams::default()
    }
}

fn with_status(id: &str, status: &str) -> TicketUpdateParams {
    TicketUpdateParams {
        status: Some(status.into()),
        ..upd(id)
    }
}

fn new_ticket(title: &str, status: &str, labels: &[&str]) -> TicketCreateParams {
    TicketCreateParams {
        title: title.into(),
        body: "body".into(),
        status: status.into(),
        target_branch: None,
        labels: labels.iter().map(|s| s.to_string()).collect(),
        priority: None,
        assignees: Vec::new(),
        blocked_by: Vec::new(),
        kind: None,
        parent_id: None,
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn stale(mock: &mut MockRepo, label: &str) -> u64 {
    mock.add_issue_with(
        "stale",
        "open",
        Some("reopened"),
        &["bug", label],
        vec![
            Ev::Labeled("bug".into()),
            Ev::Labeled(label.into()),
            Ev::Reopened,
        ],
    )
}

fn fresh(mock: &mut MockRepo, label: &str) -> u64 {
    mock.add_issue_with(
        "fresh",
        "open",
        Some("reopened"),
        &["bug", label],
        vec![
            Ev::Labeled(label.into()),
            Ev::Reopened,
            Ev::Labeled(label.into()),
        ],
    )
}

fn undecidable(mock: &mut MockRepo, label: &str) -> u64 {
    mock.add_issue_with(
        "undecidable",
        "open",
        Some("reopened"),
        &["bug", label],
        vec![],
    )
}

// --- binary & handshake ---

#[test]
fn e2e_handshake_caps() {
    let e = setup(MockRepo::new());
    let (init, v) = e.client().validate().unwrap();
    assert_eq!(init.name, "github");
    assert_eq!(init.version, env!("CARGO_PKG_VERSION"));
    let c = &init.capabilities;
    assert!(c.validate && c.watch && c.priority && c.assignees && c.blockers);
    assert!(c.integration_tree && c.scope && c.search);
    assert!(init.warnings.is_empty(), "{:?}", init.warnings);
    assert!(v.ok, "{v:?}");

    let out = Command::new(BIN).arg("--version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("ab-tickets-github {}", env!("CARGO_PKG_VERSION"))
    );
    for flag in ["--help", "-h"] {
        let out = Command::new(BIN).arg(flag).output().unwrap();
        assert!(out.status.success(), "{flag}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("usage: ab-tickets-github [--version | --help]"),
            "{flag}: {stdout}"
        );
    }
    let out = Command::new(BIN).arg("--bogus").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--help"), "{stderr}");
}

#[test]
fn e2e_search_scoped_through_core_client() {
    let mut m = MockRepo::new();
    m.add_open("login crash", &["ab-managed"]); // #1
    m.add_open("login crash elsewhere", &[]); // #2: out of scope
    m.add_closed("login old", Some("completed"), &["ab-managed"]); // #3
    m.add_open("unrelated", &["ab-managed"]); // #4
    m.add_pr("login pr"); // #5
    let e = setup_with(m, |c| c.tickets.scope_label = Some("ab-managed".into()));
    let res = e.client().search("LOGIN", None, 30).unwrap().value;
    let got: Vec<(String, String)> = res
        .tickets
        .iter()
        .map(|t| (t.id.clone(), t.status.clone()))
        .collect();
    assert_eq!(
        got,
        vec![("#3".into(), "done".into()), ("#1".into(), "triage".into())],
        "scoped, every status, search rank kept"
    );
    assert!(
        res.tickets
            .iter()
            .all(|t| !t.labels.contains(&"ab-managed".into()))
    );
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    let (q, per_page) = e.mock().search_requests().pop().unwrap();
    assert_eq!(q, "is:issue repo:octo/widgets label:\"ab-managed\" LOGIN");
    assert_eq!(per_page, 30);

    let res = e.client().search("login", Some("triage"), 1).unwrap().value;
    let ids: Vec<&str> = res.tickets.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, vec!["#1"]);

    let err = e
        .client()
        .search("login repo:evil/x", None, 30)
        .unwrap_err();
    assert_eq!(code(&err), ERR_INVALID_INPUT, "{err:#}");
}

#[test]
fn e2e_origin_remote_resolution() {
    let mut mock = MockRepo::new();
    mock.add_open("from origin", &[]);
    let e = setup_with(mock, |c| c.tickets.github.repo = None);
    let git = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(e.dir.path())
            .output()
            .unwrap();
        assert!(st.status.success(), "{st:?}");
    };
    git(&["init", "-q"]);
    git(&["remote", "add", "origin", "git@github.com:octo/widgets.git"]);
    let r = e.list(None, false);
    assert_eq!(r.tickets.len(), 1);
    assert_eq!(r.tickets[0].title, "from origin");

    // Without an origin, the error is actionable and no request is sent.
    let empty = tempfile::tempdir().unwrap();
    let before = e.mock().log.len();
    let err = TicketAdapterClient::for_config(empty.path(), &e.config)
        .unwrap()
        .list(None, false)
        .unwrap_err();
    assert_eq!(code(&err), ERR_INVALID_INPUT);
    assert!(message(&err).contains("[tickets.github].repo"), "{err:#}");
    assert_eq!(e.mock().log.len(), before);
}

// --- six statuses ---

#[test]
fn e2e_list_maps_six_statuses() {
    let mut m = MockRepo::new();
    m.add_open("triage", &["bug"]);
    m.add_open("icebox", &["autobuild:icebox"]);
    m.add_open("ready", &["AutoBuild:Ready", "docs"]);
    m.add_open("in progress", &["autobuild:in-progress"]);
    m.add_closed("completed", Some("completed"), &["autobuild:ready"]);
    m.add_closed("null reason", None, &[]);
    m.add_closed("not planned", Some("not_planned"), &[]);
    m.add_closed("duplicate", Some("duplicate"), &[]);
    let e = setup(m);
    let want = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    };
    assert_eq!(
        e.statuses(true),
        want(&[
            ("#1", "triage"),
            ("#2", "icebox"),
            ("#3", "ready"),
            ("#4", "in_progress"),
            ("#5", "done"),
            ("#6", "done"),
            ("#7", "closed"),
            ("#8", "closed"),
        ])
    );
    assert_eq!(e.statuses(false).len(), 4);
    let done: Vec<String> = e
        .list(Some("done"), false)
        .tickets
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(done, s(&["#5", "#6"]));
    let closed: Vec<String> = e
        .list(Some("closed"), false)
        .tickets
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(closed, s(&["#7", "#8"]));
    let ready = e.list(Some("ready"), false).tickets;
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].labels, s(&["docs"]), "state labels are hidden");
    assert_eq!(
        ready[0].external_url.as_deref(),
        Some("https://github.com/octo/widgets/issues/3")
    );
    assert_eq!(e.writes(), 0);
}

#[test]
fn e2e_update_transitions_all_states() {
    let e = setup(MockRepo::new());
    let t = e.create(new_ticket("walk", "triage", &["bug"])).unwrap();
    assert_eq!(t.id, "#1");
    let steps: [(&str, &str, Option<&str>, &[&str]); 6] = [
        ("icebox", "open", None, &["bug", "autobuild:icebox"]),
        ("ready", "open", None, &["bug", "autobuild:ready"]),
        (
            "in_progress",
            "open",
            None,
            &["bug", "autobuild:in-progress"],
        ),
        ("done", "closed", Some("completed"), &["bug"]),
        ("closed", "closed", Some("not_planned"), &["bug"]),
        (
            "ready",
            "open",
            Some("reopened"),
            &["bug", "autobuild:ready"],
        ),
    ];
    for (status, gh_state, reason, labels) in steps {
        let t = e.update(with_status("#1", status)).unwrap();
        assert_eq!(t.status, status);
        assert_eq!(t.labels, s(&["bug"]));
        {
            let m = e.mock();
            let i = m.issue(1);
            assert_eq!(i.state, gh_state, "{status}");
            assert_eq!(i.state_reason.as_deref(), reason, "{status}");
            assert_eq!(i.labels, s(labels), "{status}");
        }
        assert_eq!(e.get_status("#1"), status, "re-read after {status}");
    }
}

// --- PRs & IDs ---

#[test]
fn e2e_prs_excluded() {
    let mut m = MockRepo::new();
    m.add_pr("a pull request");
    m.add_open("an issue", &[]);
    let e = setup(m);
    let r = e.list(None, true);
    assert_eq!(
        r.tickets.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        ["#2"]
    );
    let g = e.client().get("#1").unwrap().value;
    assert!(g.ticket.is_none());
    assert_eq!(g.diagnostics, s(&["#1 is a pull request"]));
    assert_eq!(g.resolved_id.as_deref(), Some("#1"));
    let g = e.client().get("2").unwrap().value;
    assert_eq!(g.ticket.unwrap().id, "#2");
    assert_eq!(g.resolved_id.as_deref(), Some("#2"));
}

#[test]
fn e2e_get_accepts_id_forms() {
    let mut m = MockRepo::new();
    m.add_open("one", &[]);
    let e = setup(m);
    for id in ["#1", "1", "gh#1", "GH#1", " #001 "] {
        assert_eq!(e.get(id).expect(id).id, "#1", "{id}");
    }
    let err = e.client().get("octo/widgets#1").unwrap_err();
    assert_eq!(code(&err), ERR_INVALID_INPUT);
    assert!(e.get("#99").is_none());
}

// --- quarantine ---

#[test]
fn e2e_conflicting_state_labels_quarantined() {
    let mut m = MockRepo::new();
    m.add_open("ok", &[]);
    m.add_open(
        "conflict",
        &["autobuild:ready", "autobuild:in-progress", "bug"],
    );
    let e = setup(m);
    let r = e.list(None, false);
    assert_eq!(r.tickets.len(), 1);
    assert_eq!(r.diagnostics.len(), 1);
    assert!(r.diagnostics[0].contains("#2"), "{:?}", r.diagnostics);
    assert!(r.diagnostics[0].contains("autobuild:ready, autobuild:in-progress"));
    assert!(r.diagnostics[0].contains("ab ticket update #2 --status <state>"));

    let err = e.client().get("#2").unwrap_err();
    assert_eq!(code(&err), ERR_INVALID_INPUT);
    assert!(message(&err).contains("multiple autobuild state labels"));

    let err = e
        .update(TicketUpdateParams {
            title: Some("renamed".into()),
            ..upd("#2")
        })
        .unwrap_err();
    assert_eq!(code(&err), ERR_INVALID_INPUT);
    assert_eq!(e.writes(), 0);

    let t = e.update(with_status("#2", "ready")).unwrap();
    assert_eq!(t.status, "ready");
    assert_eq!(e.mock().issue(2).labels, s(&["bug", "autobuild:ready"]));
    assert_eq!(e.get_status("#2"), "ready");
}

// --- closing ---

#[test]
fn e2e_done_to_closed_reopens_then_recloses() {
    let mut m = MockRepo::new();
    m.add_closed("done", Some("completed"), &["bug"]);
    let e = setup(m);
    let t = e.update(with_status("#1", "closed")).unwrap();
    assert_eq!(t.status, "closed");
    let p = e.patches(1);
    assert_eq!(p.len(), 2);
    assert_eq!(p[0]["state"], "open");
    assert_eq!(p[1]["state"], "closed");
    assert_eq!(p[1]["state_reason"], "not_planned");
    let m = e.mock();
    assert_eq!(m.issue(1).state, "closed");
    assert_eq!(m.issue(1).state_reason.as_deref(), Some("not_planned"));
}

#[test]
fn e2e_close_strips_only_configured_state_labels() {
    let mut m = MockRepo::new();
    m.add_open("x", &["bug", "autobuild:ready", "autobuild:doing"]);
    let e = setup(m);
    let t = e.update(with_status("#1", "done")).unwrap();
    assert_eq!(t.status, "done");
    assert_eq!(t.labels, s(&["bug"]));
    assert_eq!(e.mock().issue(1).labels, s(&["bug", "autobuild:doing"]));
}

#[test]
fn e2e_edit_closed_duplicate_preserves_reason() {
    let mut m = MockRepo::new();
    m.add_closed("dup", Some("duplicate"), &["bug"]);
    let e = setup(m);
    let t = e
        .update(TicketUpdateParams {
            title: Some("renamed".into()),
            ..upd("#1")
        })
        .unwrap();
    assert_eq!(t.status, "closed");
    let t = e
        .update(TicketUpdateParams {
            labels: Some(s(&["docs"])),
            ..upd("#1")
        })
        .unwrap();
    assert_eq!(t.labels, s(&["docs"]));
    let t = e.update(with_status("#1", "closed")).unwrap();
    assert_eq!(t.status, "closed");
    for p in e.patches(1) {
        assert!(
            p.get("state").is_none() && p.get("state_reason").is_none(),
            "{p}"
        );
    }
    assert_eq!(
        e.patches(1).len(),
        2,
        "the explicit no-op status sends nothing"
    );
    let m = e.mock();
    assert_eq!(m.issue(1).state, "closed");
    assert_eq!(m.issue(1).state_reason.as_deref(), Some("duplicate"));
    assert_eq!(m.issue(1).title, "renamed");
    assert!(!m.issue(1).timeline.contains(&Ev::Reopened));
}

// --- reopen & heal ---

#[test]
fn e2e_reopen_fresh_keeps_state() {
    let mut m = MockRepo::new();
    fresh(&mut m, "autobuild:ready");
    let e = setup(m);
    assert_eq!(
        e.statuses(false),
        vec![("#1".to_string(), "ready".to_string())]
    );
    assert_eq!(e.get_status("#1"), "ready");
    assert_eq!(e.writes(), 0);
    // One reopen-timeline check per read, plus the list's issue listing.
    assert_eq!(e.mock().timeline_graphql_calls(), 2);
    assert_eq!(e.mock().issue_list_graphql_calls(), 1);
}

#[test]
fn e2e_reopen_stale_heals_to_triage() {
    let mut m = MockRepo::new();
    stale(&mut m, "autobuild:ready");
    let e = setup(m);
    let r = e.list(None, false);
    assert_eq!(r.tickets.len(), 1);
    assert_eq!(r.tickets[0].status, "triage");
    assert_eq!(r.tickets[0].labels, s(&["bug"]));
    assert_eq!(e.patches(1), vec![json!({"labels": ["bug"]})]);
    assert_eq!(e.mock().issue(1).labels, s(&["bug"]));
    // Healed: a re-read needs no further write.
    assert_eq!(e.get_status("#1"), "triage");
    assert_eq!(e.patches(1).len(), 1);
}

#[test]
fn e2e_reopen_undecidable_omitted() {
    let mut m = MockRepo::new();
    m.add_open("fine", &[]);
    undecidable(&mut m, "autobuild:in-progress");
    let e = setup(m);
    let r = e.list(None, false);
    assert_eq!(
        r.tickets.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        ["#1"]
    );
    assert_eq!(r.diagnostics.len(), 1);
    assert!(r.diagnostics[0].contains("#2") && r.diagnostics[0].contains("last 100"));
    let err = e.client().get("#2").unwrap_err();
    assert_eq!(code(&err), ERR_INVALID_INPUT);
    assert_eq!(e.writes(), 0);
}

#[test]
fn e2e_reopen_via_adapter_reads_fresh() {
    let mut m = MockRepo::new();
    m.add_closed(
        "closed ready",
        Some("completed"),
        &["bug", "autobuild:ready"],
    );
    let e = setup(m);
    let t = e.update(with_status("#1", "ready")).unwrap();
    assert_eq!(t.status, "ready");
    let p = e.patches(1);
    assert_eq!(
        p,
        vec![
            json!({"state": "open", "labels": ["bug"]}),
            json!({"labels": ["bug", "autobuild:ready"]}),
        ]
    );
    // The adapter's own reopen reads back Fresh: no heal write.
    assert_eq!(
        e.statuses(false),
        vec![("#1".to_string(), "ready".to_string())]
    );
    assert_eq!(e.patches(1).len(), 2);

    // Reopening to triage is a single PATCH (no state label to re-apply).
    let mut m = MockRepo::new();
    m.add_closed("closed", Some("not_planned"), &["autobuild:icebox"]);
    let e = setup(m);
    assert_eq!(
        e.update(with_status("#1", "triage")).unwrap().status,
        "triage"
    );
    assert_eq!(e.patches(1), vec![json!({"state": "open", "labels": []})]);
    assert_eq!(e.get_status("#1"), "triage");
}

#[test]
fn e2e_stale_heal_dropped_label_is_auth_error() {
    let mut m = MockRepo::new();
    stale(&mut m, "autobuild:ready");
    m.drop_label_writes = true;
    let e = setup(m);
    let err = e.client().list(None, false).unwrap_err();
    assert_eq!(code(&err), ERR_AUTH_OR_PERMISSION);
    assert!(
        message(&err).contains("label changes were dropped on #1"),
        "{err:#}"
    );
    let err = e.client().get("#1").unwrap_err();
    assert_eq!(code(&err), ERR_AUTH_OR_PERMISSION);
}

#[test]
fn e2e_stale_heal_upstream_failure_is_omitted_from_list() {
    let mut m = MockRepo::new();
    m.add_open("fine", &[]);
    stale(&mut m, "autobuild:ready");
    m.force("PATCH", "/issues/2", 0, 502);
    let e = setup(m);
    let r = e.list(None, false);
    assert_eq!(r.tickets.len(), 1);
    assert!(
        r.diagnostics[0].contains("stale label heal failed"),
        "{:?}",
        r.diagnostics
    );
    let err = e.client().get("#2").unwrap_err();
    assert_eq!(code(&err), ERR_UPSTREAM_ERROR);
}

// --- B3 update matrix ---

#[test]
fn e2e_update_title_only_fresh() {
    let mut m = MockRepo::new();
    fresh(&mut m, "autobuild:ready");
    let e = setup(m);
    let t = e
        .update(TicketUpdateParams {
            title: Some("renamed".into()),
            ..upd("#1")
        })
        .unwrap();
    assert_eq!(t.status, "ready");
    assert_eq!(e.patches(1), vec![json!({"title": "renamed"})]);
    assert_eq!(e.get_status("#1"), "ready");
}

#[test]
fn e2e_update_labels_only_fresh() {
    let mut m = MockRepo::new();
    fresh(&mut m, "autobuild:ready");
    let e = setup(m);
    let t = e
        .update(TicketUpdateParams {
            labels: Some(s(&["docs"])),
            ..upd("#1")
        })
        .unwrap();
    assert_eq!(t.status, "ready");
    assert_eq!(t.labels, s(&["docs"]));
    assert_eq!(e.mock().issue(1).labels, s(&["docs", "autobuild:ready"]));
    assert_eq!(e.get_status("#1"), "ready");
}

#[test]
fn e2e_update_title_only_stale() {
    let mut m = MockRepo::new();
    stale(&mut m, "autobuild:ready");
    let e = setup(m);
    let t = e
        .update(TicketUpdateParams {
            title: Some("renamed".into()),
            ..upd("#1")
        })
        .unwrap();
    assert_eq!(t.status, "triage");
    assert_eq!(
        e.patches(1),
        vec![json!({"title": "renamed", "labels": ["bug"]})]
    );
    assert_eq!(e.get_status("#1"), "triage");
}

#[test]
fn e2e_update_labels_only_stale() {
    let mut m = MockRepo::new();
    stale(&mut m, "autobuild:ready");
    let e = setup(m);
    let t = e
        .update(TicketUpdateParams {
            labels: Some(s(&["docs"])),
            ..upd("#1")
        })
        .unwrap();
    assert_eq!(t.status, "triage");
    assert_eq!(e.mock().issue(1).labels, s(&["docs"]));
    assert_eq!(e.get_status("#1"), "triage");
}

#[test]
fn e2e_update_title_only_undecidable() {
    let mut m = MockRepo::new();
    undecidable(&mut m, "autobuild:ready");
    let e = setup(m);
    let err = e
        .update(TicketUpdateParams {
            title: Some("renamed".into()),
            ..upd("#1")
        })
        .unwrap_err();
    assert_eq!(code(&err), ERR_INVALID_INPUT);
    assert!(message(&err).contains("pass --status to repair"), "{err:#}");
    assert_eq!(e.writes(), 0);
}

#[test]
fn e2e_update_labels_only_undecidable() {
    let mut m = MockRepo::new();
    undecidable(&mut m, "autobuild:ready");
    let e = setup(m);
    let err = e
        .update(TicketUpdateParams {
            labels: Some(s(&["docs"])),
            ..upd("#1")
        })
        .unwrap_err();
    assert_eq!(code(&err), ERR_INVALID_INPUT);
    assert_eq!(e.writes(), 0);
}

#[test]
fn e2e_update_graphql_failure_no_write() {
    let mut m = MockRepo::new();
    fresh(&mut m, "autobuild:ready");
    m.force("POST", "/graphql", 0, 502);
    let e = setup(m);
    let err = e
        .update(TicketUpdateParams {
            title: Some("renamed".into()),
            ..upd("#1")
        })
        .unwrap_err();
    assert_eq!(code(&err), ERR_UPSTREAM_ERROR);
    assert_eq!(e.writes(), 0);
}

#[test]
fn e2e_update_undecidable_explicit_status_repairs() {
    let mut m = MockRepo::new();
    undecidable(&mut m, "autobuild:ready");
    let e = setup(m);
    let t = e.update(with_status("#1", "ready")).unwrap();
    assert_eq!(t.status, "ready");
    assert_eq!(
        e.patches(1),
        vec![
            json!({"labels": ["bug"]}),
            json!({"labels": ["bug", "autobuild:ready"]}),
        ]
    );
    assert_eq!(
        e.mock().requests("POST", "/graphql").len(),
        0,
        "explicit status skips the check"
    );
    assert_eq!(e.get_status("#1"), "ready", "re-read is Fresh");
}

// --- labels ---

#[test]
fn e2e_create_unions_create_labels_case_insensitive() {
    let mut m = MockRepo::new();
    m.labels.push("bug".into());
    let e = setup_with(m, |c| {
        c.tickets.create_labels = s(&["autobuild-made", "BUG"]);
    });
    let t = e
        .create(new_ticket("new", "ready", &["bug", "docs", "Docs"]))
        .unwrap();
    assert_eq!(t.status, "ready");
    assert_eq!(t.labels, s(&["bug", "docs", "autobuild-made"]));
    let m = e.mock();
    assert_eq!(
        m.issue(1).labels,
        s(&["bug", "docs", "autobuild-made", "autobuild:ready"])
    );
    let created: Vec<String> = m
        .requests("POST", "/labels")
        .into_iter()
        .map(|l| l.body.unwrap()["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(created, s(&["docs", "autobuild-made", "autobuild:ready"]));
    let state_label = m
        .requests("POST", "/labels")
        .into_iter()
        .find(|l| l.body.as_ref().unwrap()["name"] == "autobuild:ready")
        .unwrap();
    assert_eq!(
        state_label.body.unwrap()["description"],
        "Autobuild ticket state (managed)"
    );
}

#[test]
fn e2e_create_label_race_422() {
    let mut m = MockRepo::new();
    m.label_create_race = true;
    let e = setup(m);
    let t = e
        .create(new_ticket("racy", "triage", &["fresh-label"]))
        .unwrap();
    assert_eq!(t.labels, s(&["fresh-label"]));
    assert_eq!(e.mock().requests("GET", "/labels/fresh-label").len(), 2);
}

#[test]
fn e2e_reserved_labels_refused_without_writes() {
    let mut m = MockRepo::new();
    m.add_open("x", &[]);
    let e = setup(m);
    let err = e
        .create(new_ticket("x", "triage", &["autobuild:ready"]))
        .unwrap_err();
    assert_eq!(code(&err), ERR_INVALID_INPUT);
    let err = e
        .update(TicketUpdateParams {
            labels: Some(s(&["AutoBuild:icebox"])),
            ..upd("#1")
        })
        .unwrap_err();
    assert_eq!(code(&err), ERR_INVALID_INPUT);
    assert_eq!(e.writes(), 0);
}

// --- dropped labels ---

#[test]
fn e2e_dropped_labels_create_is_auth_error() {
    let mut m = MockRepo::new();
    m.drop_label_writes = true;
    m.labels.push("bug".into());
    let e = setup(m);
    let err = e.create(new_ticket("x", "triage", &["bug"])).unwrap_err();
    assert_eq!(code(&err), ERR_AUTH_OR_PERMISSION);
    let msg = message(&err);
    assert!(msg.contains("#1") && msg.contains("issues/1"), "{msg}");
}

#[test]
fn e2e_dropped_labels_update_is_auth_error() {
    let mut m = MockRepo::new();
    m.add_open("x", &["bug"]);
    m.drop_label_writes = true;
    let e = setup(m);
    let err = e.update(with_status("#1", "ready")).unwrap_err();
    assert_eq!(code(&err), ERR_AUTH_OR_PERMISSION);
    assert!(message(&err).contains("label changes were dropped on #1"));
}

#[test]
fn e2e_create_then_close_dropped_labels_is_auth_error() {
    let mut m = MockRepo::new();
    m.drop_labels_on_close = true;
    let e = setup(m);
    let err = e.create(new_ticket("x", "done", &["bug"])).unwrap_err();
    assert_eq!(code(&err), ERR_AUTH_OR_PERMISSION);
    assert!(message(&err).contains("#1"), "{err:#}");
    // Without labels there is nothing to drop.
    let t = e.create(new_ticket("y", "closed", &[])).unwrap();
    assert_eq!(t.status, "closed");
    assert_eq!(
        e.mock().issue(2).state_reason.as_deref(),
        Some("not_planned")
    );
}

// --- partial failures ---

#[test]
fn e2e_partial_reclose_failure_names_state() {
    let mut m = MockRepo::new();
    m.add_closed("done", Some("completed"), &[]);
    m.force("PATCH", "/issues/1", 2, 500);
    let e = setup(m);
    let err = e.update(with_status("#1", "closed")).unwrap_err();
    assert_eq!(code(&err), ERR_UPSTREAM_ERROR);
    assert!(
        message(&err).contains("#1 reopened but re-close failed"),
        "{err:#}"
    );
    assert_eq!(e.mock().issue(1).state, "open");
}

#[test]
fn e2e_partial_relabel_failure_names_state() {
    let mut m = MockRepo::new();
    undecidable(&mut m, "autobuild:ready");
    m.force("PATCH", "/issues/1", 2, 500);
    let e = setup(m);
    let err = e.update(with_status("#1", "ready")).unwrap_err();
    assert_eq!(code(&err), ERR_UPSTREAM_ERROR);
    assert!(
        message(&err).contains("#1 label cleared but re-label failed"),
        "{err:#}"
    );
    assert_eq!(e.mock().issue(1).labels, s(&["bug"]));

    let mut m = MockRepo::new();
    m.add_closed("closed", Some("completed"), &[]);
    m.force("PATCH", "/issues/1", 2, 500);
    let e = setup(m);
    let err = e.update(with_status("#1", "icebox")).unwrap_err();
    assert!(
        message(&err).contains("#1 reopened but re-label failed"),
        "{err:#}"
    );
}

// --- validate (B5) ---

fn validate(e: &E) -> (bool, Vec<String>, Vec<String>) {
    let (_, v) = e.client().validate().unwrap();
    (v.ok, v.errors, v.warnings)
}

#[test]
fn e2e_validate_matrix() {
    let e = setup(MockRepo::new());
    for role in ["admin", "maintain", "push", "triage"] {
        let mut perms = json!({"admin": false, "maintain": false, "push": false, "triage": false, "pull": true});
        perms[role] = json!(true);
        e.mock().permissions = Some(perms);
        let (ok, errors, _) = validate(&e);
        assert!(ok, "{role}: {errors:?}");
    }

    e.mock().permissions = Some(
        json!({"admin": false, "maintain": false, "push": false, "triage": false, "pull": true}),
    );
    let (ok, errors, _) = validate(&e);
    assert!(!ok);
    assert!(
        errors[0].contains("requires triage, write, maintain or admin"),
        "{errors:?}"
    );

    e.mock().permissions = None;
    let (ok, errors, _) = validate(&e);
    assert!(!ok, "absent permissions fail closed");
    assert!(errors[0].contains("no `permissions`"), "{errors:?}");

    {
        let mut m = e.mock();
        m.permissions = Some(json!({"push": true}));
        m.has_issues = false;
    }
    let (ok, errors, _) = validate(&e);
    assert!(!ok);
    assert!(errors[0].contains("Issues are disabled"), "{errors:?}");
    e.mock().has_issues = true;

    e.mock().force_exact("GET", "/repos/octo/widgets", 1, 401);
    let (ok, errors, _) = validate(&e);
    assert!(!ok);
    assert!(errors[0].contains("invalid or expired"), "{errors:?}");

    e.mock().force_exact("GET", "/repos/octo/widgets", 1, 404);
    let (ok, errors, _) = validate(&e);
    assert!(!ok);
    assert!(
        errors[0].contains("not found or not accessible"),
        "{errors:?}"
    );

    assert!(validate(&e).0, "back to healthy");
}

#[test]
fn e2e_validate_config_errors() {
    for (f, needle) in [
        (
            Box::new(|c: &mut Config| c.tickets.ready_labels = s(&["autobuild:ready"]))
                as Box<dyn Fn(&mut Config)>,
            "ready_labels entry",
        ),
        (
            Box::new(|c: &mut Config| c.tickets.create_labels = s(&["autobuild:x"])),
            "create_labels entry",
        ),
        (
            Box::new(|c: &mut Config| {
                c.tickets
                    .github
                    .state_labels
                    .insert("ready".into(), "".into());
            }),
            "nonempty",
        ),
    ] {
        let e = setup_with(MockRepo::new(), |c| f(c));
        let (ok, errors, _) = validate(&e);
        assert!(!ok);
        assert!(errors.iter().any(|x| x.contains(needle)), "{errors:?}");
        let err = e.client().list(None, false).unwrap_err();
        assert_eq!(code(&err), ERR_INVALID_INPUT);
    }
}

#[test]
fn e2e_validate_no_credential_and_missing_ready_label() {
    let empty_path = tempfile::tempdir().unwrap();
    let e = setup_with(MockRepo::new(), |c| {
        let cmd = c.tickets.command.as_mut().unwrap();
        let base = cmd
            .iter()
            .find(|a| a.starts_with("AB_GITHUB_API_BASE="))
            .unwrap()
            .clone();
        *cmd = vec![
            "env".into(),
            "-u".into(),
            "GITHUB_TOKEN".into(),
            "-u".into(),
            "GH_TOKEN".into(),
            format!("PATH={}", empty_path.path().display()),
            base,
            BIN.into(),
        ];
    });
    let (ok, errors, _) = validate(&e);
    assert!(!ok);
    assert!(errors[0].contains("gh auth login"), "{errors:?}");
    let err = e.client().list(None, false).unwrap_err();
    assert_eq!(code(&err), ERR_AUTH_OR_PERMISSION);
    assert!(e.mock().log.is_empty());

    let mut m = MockRepo::new();
    m.labels.push("groomed".into());
    m.seed_managed_labels();
    let e = setup_with(m, |c| {
        c.tickets.ready_labels = s(&["groomed", "Needs Spec"])
    });
    let (ok, errors, warnings) = validate(&e);
    assert!(ok, "{errors:?}");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("`Needs Spec` does not exist"));
    assert_eq!(e.mock().requests("GET", "/labels/Needs%20Spec").len(), 1);
}

#[test]
fn e2e_validate_reports_missing_managed_labels_through_core() {
    let e = setup(MockRepo::new());
    let (ok, errors, warnings) = validate(&e);
    assert!(ok, "{errors:?}");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]
            .starts_with("Autobuild-managed labels missing on octo/widgets: `autobuild:icebox`"),
        "{warnings:?}"
    );
    assert!(
        warnings[0].ends_with(
            "gh label create 'node' --repo octo/widgets --color 0e8a16 --description 'Autobuild integration node'"
        ),
        "{warnings:?}"
    );

    let mut m = MockRepo::new();
    m.seed_managed_labels();
    let (ok, _, warnings) = validate(&setup(m));
    assert!(ok);
    assert!(warnings.is_empty(), "{warnings:?}");
}

// --- unsupported fields ---

#[test]
fn e2e_target_branch_and_missing_tickets_refused() {
    let mut m = MockRepo::new();
    m.add_open("x", &[]);
    let e = setup(m);
    let mut p = new_ticket("x", "triage", &[]);
    p.target_branch = Some("release".into());
    let err = e.create(p).unwrap_err();
    assert_eq!(code(&err), ERR_UNSUPPORTED_CAPABILITY);
    let err = e
        .update(TicketUpdateParams {
            target_branch: Some("release".into()),
            ..upd("#1")
        })
        .unwrap_err();
    assert_eq!(code(&err), ERR_UNSUPPORTED_CAPABILITY);
    assert_eq!(e.writes(), 0);
    let err = e.update(with_status("#7", "ready")).unwrap_err();
    assert_eq!(code(&err), ERR_NOT_FOUND);
    let err = e.client().add_blocker("#7", "#1").unwrap_err();
    assert_eq!(code(&err), ERR_NOT_FOUND);
    let err = e.client().add_blocker("#1", "other/repo#7").unwrap_err();
    assert_eq!(code(&err), ERR_INVALID_INPUT);
    assert_eq!(e.writes(), 0);
}

#[test]
fn e2e_tickets_round_trip_into_board_tickets() {
    let mut m = MockRepo::new();
    m.add_open("mirrored", &["autobuild:ready", "bug"]);
    let e = setup(m);
    let wire = e.get("#1").unwrap();
    let ticket = autobuild::tickets::wire_ticket_to_board(wire, "github", "main").unwrap();
    assert_eq!(ticket.status, "ready");
    assert_eq!(ticket.target_branch, "main");
    assert_eq!(ticket.labels, s(&["bug"]));
    assert!(Path::new(BIN).is_file());
}

// --- T-26 primitives through the real binary (E1) ---

fn primitives_fixture() -> MockRepo {
    let mut m = MockRepo::new();
    m.add_open("Prereq", &[]); // #1
    m.add_node("Epic", &[]); // #2
    m.assignable.push("bob".into());
    m
}

#[test]
fn e2e_primitives_through_the_stdio_bridge() {
    let e = setup(primitives_fixture());
    let mut p = new_ticket("Child", "ready", &["bug"]);
    p.priority = Some("high".into());
    p.assignees = s(&["me"]);
    p.parent_id = Some("#2".into());
    p.blocked_by = s(&["#1"]);
    let t = e.create(p).unwrap();
    assert_eq!(t.id, "#3");
    assert_eq!(t.status, "ready");
    assert_eq!(t.priority, "high");
    assert_eq!(t.assignees, s(&["octocat"]));
    assert_eq!(t.parent_id.as_deref(), Some("#2"));
    assert_eq!(t.blocked_by, s(&["#1"]));
    assert!(!t.blockers_resolved);
    assert_eq!(t.labels, s(&["bug"]));
    {
        let m = e.mock();
        let i = m.issue(3);
        assert_eq!(i.labels, s(&["bug", "priority:high", "autobuild:ready"]));
        assert_eq!(i.parent, Some(local(2)));
        assert_eq!(i.blocked_by, vec![local(1)]);
    }
    assert_eq!(e.get("#3").unwrap(), t);

    // DELETE with a JSON body through real ureq.
    let t = e
        .update(TicketUpdateParams {
            priority: Some("low".into()),
            assignees: Some(s(&["bob"])),
            parent_id: Some(None),
            ..upd("#3")
        })
        .unwrap();
    assert_eq!(t.priority, "low");
    assert_eq!(t.assignees, s(&["bob"]));
    assert_eq!(t.parent_id, None);
    {
        let m = e.mock();
        let del = m.requests("DELETE", "/issues/2/sub_issue");
        assert_eq!(del.len(), 1);
        assert_eq!(del[0].body, Some(json!({"sub_issue_id": 1003})));
        assert_eq!(m.issue(3).parent, None);
    }

    let c = e.client();
    let r = c.add_blocker("#3", "#2").unwrap().value;
    assert_eq!(r.ticket.blocked_by, s(&["#1", "#2"]));
    let r = c.remove_blocker("#3", "#1").unwrap().value;
    assert_eq!(r.ticket.blocked_by, s(&["#2"]));
    assert!(
        e.mock()
            .logged("DELETE /issues/3/dependencies/blocked_by/1001")
    );
    let got = e.get("#3").unwrap();
    assert_eq!(got.blocked_by, s(&["#2"]));
    assert_eq!(got.priority, "low");

    // Promotion creates the exact `node` label; a node with a child refuses
    // demotion.
    let t = e
        .update(TicketUpdateParams {
            kind: Some("node".into()),
            ..upd("#3")
        })
        .unwrap();
    assert_eq!(t.kind, "node");
    assert_eq!(
        e.mock().issue(3).labels,
        s(&["bug", "priority:low", "node", "autobuild:ready"])
    );
    e.mock().set_parent(1, 3);
    let err = e
        .update(TicketUpdateParams {
            kind: Some("work".into()),
            ..upd("#3")
        })
        .unwrap_err();
    assert_eq!(code(&err), ERR_INVALID_INPUT, "{err:#}");
    assert!(
        message(&err).contains("still has 1 sub-issue(s) (#1)"),
        "{err:#}"
    );
}

// --- Service-level tests (the `ab ticket …` code path) ---

struct Svc {
    e: E,
    root: TempDir,
}

impl Svc {
    /// An unscoped (`scope_label = ""`) GitHub repository, so every seeded
    /// issue is a ticket.
    fn new(mock: MockRepo) -> Self {
        Self::with_scope_line(mock, "scope_label = \"\"\n")
    }

    /// `scope_line` is written verbatim into `[tickets]` (empty = the key is
    /// omitted, so the `autobuild` default applies).
    fn with_scope_line(mock: MockRepo, scope_line: &str) -> Self {
        let e = setup(mock);
        let root = tempfile::tempdir().unwrap();
        let st = Command::new("git")
            .args(["init", "-q"])
            .current_dir(root.path())
            .status()
            .unwrap();
        assert!(st.success());
        let cmd = e.config.tickets.command.clone().unwrap();
        let cmd_toml = format!(
            "[{}]",
            cmd.iter()
                .map(|a| format!("{a:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        std::fs::write(
            root.path().join("autobuild.toml"),
            format!(
                "base_branch = \"main\"\n\n[tickets]\nsource = \"github\"\ncommand = {cmd_toml}\n{scope_line}intake_wake = true\n\n[tickets.github]\nrepo = \"octo/widgets\"\n"
            ),
        )
        .unwrap();
        Self { e, root }
    }

    fn svc(&self) -> Service {
        Service::for_repo(self.root.path().to_path_buf(), "director".into(), None)
            .unwrap()
            .with_state_home(self.root.path().join(".autobuild/test-state"))
    }

    fn row(&self, id: &str) -> autobuild::board::Ticket {
        self.svc()
            .open_board()
            .unwrap()
            .get_ticket(id)
            .unwrap()
            .expect("mirror row")
    }

    fn intake(&self) -> usize {
        self.svc()
            .msg_read("intake", None, None, 100)
            .unwrap()
            .len()
    }
}

/// tickets.md §1: `source = "github"` without `scope_label` manages only
/// `autobuild`-labelled issues, and `ab ticket create` applies the label.
#[test]
fn svc_default_github_scope_is_autobuild() {
    let mut m = MockRepo::new();
    m.seed_managed_labels();
    let ours = m.add_open("Ours", &["autobuild", "autobuild:ready"]);
    m.add_open("A human issue", &["bug"]);
    let sv = Svc::with_scope_line(m, "");
    let svc = sv.svc();

    let listed: Vec<String> = svc
        .ticket_list(None, false)
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(listed, vec![format!("#{ours}")]);

    let t = svc
        .ticket_create_with_options(
            "New",
            "body",
            "triage",
            None,
            CreateTicketOptions::default(),
        )
        .unwrap();
    let n: u64 = t.id.trim_start_matches('#').parse().unwrap();
    let m = sv.e.mock();
    assert!(
        m.issue(n).labels.iter().any(|l| l == "autobuild"),
        "{:?}",
        m.issue(n).labels
    );
    let posts = m.requests("POST", "/issues");
    let post = posts
        .iter()
        .find(|l| l.path.ends_with("/issues"))
        .expect("create POST");
    let labels = post.body.as_ref().unwrap()["labels"].clone();
    assert!(
        labels.as_array().unwrap().iter().any(|l| l == "autobuild"),
        "{labels}"
    );
}

#[test]
fn sv1_sv3_sv4_service_results_and_mirror_rows_are_hydrated() {
    let sv = Svc::new(primitives_fixture());
    let svc = sv.svc();

    // SV1: a staged, blocked ready create posts nothing to #intake.
    let t = svc
        .ticket_create_with_options(
            "Child",
            "body",
            "ready",
            None,
            CreateTicketOptions {
                priority: Some("high".into()),
                assignees: s(&["me"]),
                blocked_by: s(&["#1"]),
                parent_id: Some("#2".into()),
                ..CreateTicketOptions::default()
            },
        )
        .unwrap();
    assert_eq!(t.id, "#3");
    assert_eq!(t.status, "ready");
    assert_eq!(t.blocked_by, s(&["#1"]));
    assert!(!t.blockers_resolved);
    assert_eq!(t.unresolved_blockers, s(&["#1"]));
    assert_eq!(t.priority, "high");
    assert_eq!(t.assignees, s(&["octocat"]));
    assert_eq!(t.parent_id.as_deref(), Some("#2"));
    let row = sv.row("#3");
    assert_eq!(row.blocked_by, s(&["#1"]));
    assert!(!row.blockers_resolved);
    assert_eq!(row.parent_id.as_deref(), Some("#2"));
    assert_eq!(row.priority, "high");
    assert_eq!(sv.intake(), 0);

    // A title-only update keeps the blockers in the result and the mirror.
    let t = svc
        .ticket_update_with_options(
            "#3",
            UpdateTicketOptions {
                title: Some("Renamed".into()),
                ..UpdateTicketOptions::default()
            },
        )
        .unwrap();
    assert_eq!(t.title, "Renamed");
    assert_eq!(t.blocked_by, s(&["#1"]));
    assert!(!t.blockers_resolved);
    let row = sv.row("#3");
    assert_eq!(row.title, "Renamed");
    assert_eq!(row.blocked_by, s(&["#1"]));
    assert!(!row.blockers_resolved);
    assert_eq!(sv.intake(), 0, "a blocked ready ticket is never announced");

    // SV4: block / unblock / update results and mirror rows before any show.
    let t = svc.ticket_block("#3", "#2").unwrap();
    assert_eq!(t.blocked_by, s(&["#1", "#2"]));
    assert_eq!(sv.row("#3").blocked_by, s(&["#1", "#2"]));
    let t = svc.ticket_unblock("#3", "#2").unwrap();
    assert_eq!(t.blocked_by, s(&["#1"]));
    assert_eq!(sv.row("#3").blocked_by, s(&["#1"]));
    let t = svc
        .ticket_update_with_options(
            "#3",
            UpdateTicketOptions {
                priority: Some("low".into()),
                parent_id: Some(None),
                ..UpdateTicketOptions::default()
            },
        )
        .unwrap();
    assert_eq!(t.priority, "low");
    assert_eq!(t.parent_id, None);
    let row = sv.row("#3");
    assert_eq!(row.priority, "low");
    assert_eq!(row.parent_id, None);
    assert_eq!(row.blocked_by, s(&["#1"]));
    assert!(!row.blockers_resolved);
    let shown = svc.ticket_show("#3").unwrap();
    assert_eq!(shown.blocked_by, row.blocked_by);
    assert_eq!(shown.priority, row.priority);
    assert_eq!(sv.intake(), 0);

    // SV3: closing the blocker on GitHub resolves it on the next show.
    {
        let mut m = sv.e.mock();
        let b = m.issue_mut(1);
        b.state = "closed".into();
        b.state_reason = Some("completed".into());
    }
    let shown = svc.ticket_show("#3").unwrap();
    assert!(shown.blockers_resolved);
    assert!(shown.unresolved_blockers.is_empty());
}

#[test]
fn sv2_hydration_failure_leaves_the_mirror_untouched() {
    let sv = Svc::new(primitives_fixture());
    let svc = sv.svc();
    svc.ticket_create_with_options(
        "Child",
        "body",
        "ready",
        None,
        CreateTicketOptions {
            blocked_by: s(&["#1"]),
            ..CreateTicketOptions::default()
        },
    )
    .unwrap();
    let before = sv.row("#3");
    sv.e.mock()
        .force("GET", "/issues/3/dependencies/blocked_by", 0, 500);
    let err = svc
        .ticket_update_with_options(
            "#3",
            UpdateTicketOptions {
                title: Some("Renamed".into()),
                ..UpdateTicketOptions::default()
            },
        )
        .unwrap_err();
    assert_eq!(code(&err), ERR_UPSTREAM_ERROR, "{err:#}");
    assert_eq!(sv.e.mock().issue(3).title, "Renamed", "the PATCH landed");
    let after = sv.row("#3");
    assert_eq!(after.title, before.title, "no mirror upsert on failure");
    assert_eq!(after.blocked_by, before.blocked_by);
    assert_eq!(after.blockers_resolved, before.blockers_resolved);
    assert_eq!(after.updated_at, before.updated_at);
    assert_eq!(sv.intake(), 0);
}

// --- manual acceptance fixture ---

/// Serves the manual-acceptance fixture on loopback for `T26_MOCK_SECS`
/// (default 600) seconds and prints a runnable `ab` command block. Run with
/// `cargo test -p ab-tickets-github --test e2e -- --ignored serve_mock_for_manual_acceptance --nocapture`.
#[test]
#[ignore]
fn serve_mock_for_manual_acceptance() {
    let mut m = MockRepo::new();
    let epic = m.add_node("Epic", &[]); // #1
    let prereq = m.add_open("Prereq", &[]); // #2
    let other = m.add_node("Other node", &[]); // #3
    let fparent = m.add_foreign("other/repo", 5, "Foreign parent", "open", None);
    let aliased = m.add_open("Foreign-parented", &[]); // #4
    m.set_parent_key(local(aliased), fparent);
    let five = m.add_node("Local five", &[]); // #5
    let keep = m.add_open("Persistent child of Epic", &[]); // #6
    m.set_parent(keep, epic);
    let f7 = m.add_foreign("other/repo", 7, "Foreign blocker", "open", None);
    m.add_blocker_edge(prereq, f7);
    m.assignable.push("bob".into());
    let next = m.next_number; // the ticket the script creates
    let server = MockServer::start(m);
    let wt = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .to_path_buf();
    let bin = wt.join("target/debug/ab-tickets-github");
    let url = &server.base;
    println!("MOCK_URL={url}");
    println!(
        "fixture (octo/widgets; viewer octocat; assignable octocat, bob): #{epic} node Epic (child #{keep}), #{prereq} Prereq (blocked by other/repo#7), #{other} node Other node, #{aliased} parented by other/repo#5, #{five} node Local five"
    );
    let script = [
        "# Terminal B".to_string(),
        "S=$(mktemp -d) && cd \"$S\" && git init -q && export AB_REPO_ROOT=\"$PWD\"".into(),
        "ab init".into(),
        "cat >> autobuild.toml <<'TOML'".into(),
        "[tickets]".into(),
        "source = \"github\"".into(),
        "scope_label = \"\"   # every seeded issue (the default scope is `autobuild`)".into(),
        format!(
            "command = [\"env\", \"AB_GITHUB_API_BASE={url}\", \"GITHUB_TOKEN=x\", \"{}\"]",
            bin.display()
        ),
        "[tickets.github]".into(),
        "repo = \"octo/widgets\"".into(),
        "TOML".into(),
        "ab ticket validate".into(),
        format!("ab ticket update '#{epic}' --kind work   # refused: still has sub-issues"),
        format!(
            "ab ticket create \"Child work\" --status ready --priority high --assignee me --kind work --parent '#{epic}' --blocked-by '#{prereq}'   # -> #{next}"
        ),
        format!("ab ticket show '#{next}'"),
        format!("ab ticket update '#{next}' --priority low --assignees bob --parent '#{other}'"),
        format!("ab ticket show '#{next}'"),
        format!("ab ticket update '#{next}' --clear-parent && ab ticket show '#{next}'"),
        format!("ab ticket block '#{next}' --by '#{aliased}' && ab ticket show '#{next}'"),
        format!("ab ticket unblock '#{next}' --by '#{aliased}' && ab ticket show '#{next}'"),
        format!(
            "ab ticket block '#{next}' --by 'other/repo#7'   # refused: add cross-repo deps on GitHub"
        ),
        format!("ab ticket unblock '#{prereq}' --by 'other/repo#7' && ab ticket show '#{prereq}'"),
        format!(
            "ab ticket show '#{aliased}'   # parent none (foreign parent; local #{five} unused)"
        ),
        format!("ab ticket update '#{epic}' --kind work   # still refused (#{keep} remains)"),
        "ab ticket list --status ready".into(),
    ];
    println!("\n{}\n", script.join("\n"));
    let secs: u64 = std::env::var("T26_MOCK_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(600);
    std::thread::sleep(std::time::Duration::from_secs(secs));
}
