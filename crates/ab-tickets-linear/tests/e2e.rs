//! End-to-end tests: the real `ab-tickets-linear` binary, driven by core's
//! `TicketAdapterClient` and `Service`, against the offline stateful Linear
//! mock on `127.0.0.1`. `ab` strips inherited `AB_*` variables from adapter
//! children, so the mock URL and key are injected through an `env` wrapper.

#![cfg(unix)]

mod support;

use std::process::Command;
use std::sync::MutexGuard;

use ab_ticket_protocol::{
    ERR_AUTH_OR_PERMISSION, ERR_INVALID_INPUT, ERR_NOT_FOUND, TicketCreateParams,
    TicketUpdateParams, WireTicket,
};
use autobuild::board::{CreateTicketOptions, UpdateTicketOptions};
use autobuild::config::Config;
use autobuild::service::Service;
use autobuild::tickets::adapter::{AdapterRpcError, TicketAdapterClient};
use support::mock_linear::{KEY, MockLinear, MockServer, State};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_ab-tickets-linear");

/// `env` arguments that clear proxies (the mock is loopback-only) and point
/// the adapter at the mock.
fn env_prefix(url: &str, key: Option<&str>) -> Vec<String> {
    let mut cmd: Vec<String> = vec!["env".into()];
    for p in [
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "https_proxy",
        "http_proxy",
        "all_proxy",
        "LINEAR_API_KEY",
    ] {
        cmd.push("-u".into());
        cmd.push(p.into());
    }
    cmd.push(format!("AB_LINEAR_API_URL={url}"));
    if let Some(k) = key {
        cmd.push(format!("LINEAR_API_KEY={k}"));
    }
    cmd
}

struct E {
    server: MockServer,
    dir: TempDir,
    config: Config,
}

fn setup_with(state: State, f: impl FnOnce(&mut Config)) -> E {
    let server = MockServer::start(MockLinear::new(state));
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config {
        base_branch: "main".into(),
        ..Config::default()
    };
    config.tickets.source = "linear".into();
    let mut cmd = env_prefix(&server.url, Some(KEY));
    cmd.push(BIN.into());
    config.tickets.command = Some(cmd);
    config.tickets.linear.team_key = Some("ENG".into());
    f(&mut config);
    E {
        server,
        dir,
        config,
    }
}

fn setup(state: State) -> E {
    setup_with(state, |_| {})
}

impl E {
    fn client(&self) -> TicketAdapterClient {
        TicketAdapterClient::for_config(self.dir.path(), &self.config).unwrap()
    }

    fn mock(&self) -> MutexGuard<'_, State> {
        self.server.mock.lock()
    }
}

impl Drop for E {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.server.mock.assert_within_budget();
        }
    }
}

#[track_caller]
fn code(err: &anyhow::Error) -> i64 {
    err.chain()
        .find_map(|c| c.downcast_ref::<AdapterRpcError>())
        .map(|e| e.code)
        .unwrap_or_else(|| panic!("not an adapter RPC error: {err:#}"))
}

fn upd(id: &str) -> TicketUpdateParams {
    TicketUpdateParams {
        id: id.into(),
        ..TicketUpdateParams::default()
    }
}

fn new_ticket(title: &str, status: &str) -> TicketCreateParams {
    TicketCreateParams {
        title: title.into(),
        body: "body".into(),
        status: status.into(),
        target_branch: None,
        labels: Vec::new(),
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

fn fixture() -> State {
    let mut m = State::standard();
    m.add("ENG", "Prereq", "Todo", &[]); // ENG-1
    m.add("ENG", "Epic", "Backlog", &["node"]); // ENG-2
    m.add("ENG", "Shipped", "Done", &["bug"]); // ENG-3
    m.add("OPS", "Elsewhere", "Todo", &[]); // OPS-1
    m
}

#[test]
fn e2e_validate() {
    let e = setup(fixture());
    let (init, v) = e.client().validate().unwrap();
    assert_eq!(init.name, "linear");
    assert!(init.capabilities.search && init.capabilities.integration_tree);
    assert!(v.ok, "{v:?}");

    let nokey = setup_with(fixture(), |c| {
        let mut cmd = env_prefix("http://127.0.0.1:9/graphql", None);
        cmd.push(BIN.into());
        c.tickets.command = Some(cmd);
    });
    let (_, v) = nokey.client().validate().unwrap();
    assert!(!v.ok);
    assert!(v.errors[0].contains("LINEAR_API_KEY"), "{v:?}");

    let team = setup_with(fixture(), |c| {
        c.tickets.linear.team_key = Some("NOPE".into())
    });
    let (_, v) = team.client().validate().unwrap();
    assert!(!v.ok);
    assert!(v.errors[0].contains("NOPE"), "{v:?}");

    // `Config::load` refuses an emailed `ready_assignee` for Linear; a
    // constructed config reaches the adapter's own check, which names the
    // display name to use.
    let email = setup_with(fixture(), |c| {
        c.tickets.ready_assignee = Some("bob@example.com".into())
    });
    let (_, v) = email.client().validate().unwrap();
    assert!(!v.ok);
    assert!(
        v.errors
            .iter()
            .any(|e| e.contains("set it to the display name `bob`")),
        "{v:?}"
    );
}

#[test]
fn e2e_reads() {
    let e = setup(fixture());
    let ids = |r: Vec<WireTicket>| r.into_iter().map(|t| t.id).collect::<Vec<_>>();
    let c = e.client();
    assert_eq!(
        ids(c.list(None, false).unwrap().value.tickets),
        ["ENG-1", "ENG-2"]
    );
    assert_eq!(
        ids(c.list(None, true).unwrap().value.tickets),
        ["ENG-1", "ENG-2", "ENG-3"]
    );
    assert_eq!(
        ids(c.list(Some("icebox"), false).unwrap().value.tickets),
        ["ENG-2"]
    );
    let t = c.get("eng-2").unwrap().value.ticket.unwrap();
    assert_eq!(t.kind, "node");
    assert_eq!(t.status, "icebox");
    assert!(t.labels.is_empty());
    let t = c.get("3").unwrap().value.ticket.unwrap();
    assert_eq!((t.status.as_str(), t.labels.clone()), ("done", s(&["bug"])));
    assert!(c.get("ENG-99").unwrap().value.ticket.is_none());
    assert_eq!(code(&c.get("OPS-1").unwrap_err()), ERR_NOT_FOUND);
    assert_eq!(code(&c.get("#5").unwrap_err()), ERR_INVALID_INPUT);
    let r = c.search("prereq", None, 10).unwrap().value;
    assert_eq!(ids(r.tickets), ["ENG-1"]);
}

#[test]
fn e2e_writes_and_blockers() {
    let e = setup(fixture());
    let c = e.client();
    let t = c
        .create(&TicketCreateParams {
            priority: Some("high".into()),
            assignees: s(&["me"]),
            blocked_by: s(&["ENG-1", "OPS-1"]),
            parent_id: Some("ENG-2".into()),
            labels: s(&["feature"]),
            ..new_ticket("Child", "ready")
        })
        .unwrap()
        .value
        .ticket;
    assert_eq!(t.id, "ENG-4");
    assert_eq!(t.status, "ready");
    assert_eq!(t.priority, "high");
    assert_eq!(t.assignees, s(&["alice"]));
    assert_eq!(t.parent_id.as_deref(), Some("ENG-2"));
    assert_eq!(t.blocked_by, s(&["ENG-1", "OPS-1"]));
    assert_eq!(t.unresolved_blockers, s(&["ENG-1", "OPS-1"]));
    assert_eq!(t.labels, s(&["feature"]));

    let t = c
        .update(&TicketUpdateParams {
            status: Some("in_progress".into()),
            assignees: Some(s(&["bob@example.com"])),
            ..upd("ENG-4")
        })
        .unwrap()
        .value
        .ticket;
    assert_eq!(t.status, "in_progress");
    assert_eq!(t.assignees, s(&["bob"]));

    let t = c.remove_blocker("ENG-4", "OPS-1").unwrap().value.ticket;
    assert_eq!(t.blocked_by, s(&["ENG-1"]));
    let t = c.add_blocker("ENG-4", "ENG-3").unwrap().value.ticket;
    assert_eq!(t.blocked_by, s(&["ENG-1", "ENG-3"]));
    assert_eq!(t.unresolved_blockers, s(&["ENG-1"]));

    let err = c
        .create(&TicketCreateParams {
            labels: s(&["node"]),
            ..new_ticket("x", "triage")
        })
        .unwrap_err();
    assert_eq!(code(&err), ERR_INVALID_INPUT);
    e.mock().force("AbIssue", 401, serde_json::json!({}), &[]);
    assert_eq!(code(&c.get("ENG-1").unwrap_err()), ERR_AUTH_OR_PERMISSION);
}

// --- through core's Service (and the Board mirror) ---

struct Svc {
    e: E,
    root: TempDir,
}

impl Svc {
    fn new(state: State, extra_tickets: &str) -> Self {
        let e = setup(state);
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
                "base_branch = \"main\"\n\n[tickets]\nsource = \"linear\"\ncommand = {cmd_toml}\n{extra_tickets}intake_wake = true\n\n[tickets.linear]\nteam_key = \"ENG\"\n"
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

#[test]
fn svc_validate_list_show_and_search() {
    let sv = Svc::new(fixture(), "");
    let svc = sv.svc();
    let v = svc.ticket_validate().unwrap();
    assert_eq!(v.adapter_name, "linear");
    assert!(v.ok, "{v:?}");
    let listed: Vec<String> = svc
        .ticket_list(None, false)
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(listed, s(&["ENG-1", "ENG-2"]));
    assert_eq!(svc.ticket_show("ENG-2").unwrap().kind, "node");
    let err = svc.ticket_show("ENG-99").unwrap_err();
    assert!(
        format!("{err:#}").contains("ticket not found: ENG-99"),
        "{err:#}"
    );
    // Core reports the adapter's -32001 (another team's issue) as not found.
    let err = svc.ticket_show("OPS-7").unwrap_err();
    assert!(
        format!("{err:#}").contains("ticket not found: OPS-7"),
        "{err:#}"
    );
    assert_eq!(
        code(&sv.e.client().get("OPS-7").unwrap_err()),
        ERR_NOT_FOUND
    );
    let r = svc.ticket_search_report("epic", None, None).unwrap();
    let found: Vec<String> = r.tickets.into_iter().map(|t| t.id).collect();
    assert_eq!(found, s(&["ENG-2"]));
}

#[test]
fn svc_results_and_mirror_rows_are_hydrated() {
    let sv = Svc::new(fixture(), "");
    let svc = sv.svc();
    // A staged, blocked ready create posts nothing to #intake.
    let t = svc
        .ticket_create_with_options(
            "Child",
            "body",
            "ready",
            None,
            CreateTicketOptions {
                priority: Some("high".into()),
                assignees: s(&["me"]),
                blocked_by: s(&["ENG-1"]),
                parent_id: Some("ENG-2".into()),
                ..CreateTicketOptions::default()
            },
        )
        .unwrap();
    assert_eq!(t.id, "ENG-4");
    assert_eq!(t.status, "ready");
    assert!(!t.blockers_resolved);
    let row = sv.row("ENG-4");
    assert_eq!(row.blocked_by, s(&["ENG-1"]));
    assert_eq!(row.parent_id.as_deref(), Some("ENG-2"));
    assert_eq!(row.priority, "high");
    assert_eq!(row.assignees, s(&["alice"]));
    assert_eq!(sv.intake(), 0);

    let t = svc
        .ticket_update_with_options(
            "ENG-4",
            UpdateTicketOptions {
                title: Some("Renamed".into()),
                parent_id: Some(None),
                ..UpdateTicketOptions::default()
            },
        )
        .unwrap();
    assert_eq!(t.title, "Renamed");
    assert_eq!(t.parent_id, None);
    assert_eq!(sv.row("ENG-4").title, "Renamed");

    let t = svc.ticket_block("ENG-4", "ENG-3").unwrap();
    assert_eq!(t.blocked_by, s(&["ENG-1", "ENG-3"]));
    assert_eq!(sv.row("ENG-4").blocked_by, s(&["ENG-1", "ENG-3"]));
    let t = svc.ticket_unblock("ENG-4", "ENG-3").unwrap();
    assert_eq!(t.blocked_by, s(&["ENG-1"]));

    // Completing the blocker in Linear resolves it on the next show.
    sv.e.mock().set_state("ENG-1", "Done");
    let shown = svc.ticket_show("ENG-4").unwrap();
    assert!(shown.blockers_resolved);
    assert!(shown.unresolved_blockers.is_empty());
}

#[test]
fn svc_scoped_install_manages_only_labelled_issues() {
    let mut m = fixture();
    m.add("ENG", "Ours", "Todo", &["ab"]); // ENG-4
    let sv = Svc::new(m, "scope_label = \"ab\"\n");
    let svc = sv.svc();
    let listed: Vec<String> = svc
        .ticket_list(None, false)
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(listed, s(&["ENG-4"]));
    let t = svc
        .ticket_create_with_options(
            "New",
            "body",
            "triage",
            None,
            CreateTicketOptions::default(),
        )
        .unwrap();
    assert_eq!(t.id, "ENG-5");
    assert!(
        t.labels.is_empty(),
        "the scope label is hidden: {:?}",
        t.labels
    );
    assert_eq!(sv.e.mock().label_names("ENG-5"), s(&["ab"]));
    let err = svc.ticket_show("ENG-1").unwrap_err();
    assert!(
        format!("{err:#}").contains("ticket not found: ENG-1"),
        "{err:#}"
    );
    let mut cfg = sv.e.config.clone();
    cfg.tickets.scope_label = Some("ab".into());
    let client = TicketAdapterClient::for_config(sv.e.dir.path(), &cfg).unwrap();
    let err = client.get("ENG-1").unwrap_err();
    assert_eq!(code(&err), ERR_NOT_FOUND);
    assert!(format!("{err:#}").contains("out of scope"), "{err:#}");
}
