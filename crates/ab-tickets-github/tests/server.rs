//! In-process server tests: `Session::handle_line` / `run_with_limit` over a
//! `FakeGitHubTransport` backed by the stateful mock, a manual clock and an
//! in-memory environment.

mod support;

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use ab_github::EnvSource;
use ab_github::testing::{FakeCommandRunner, FakeGitHubTransport, ManualClock};
use ab_ticket_protocol::{
    ERR_AUTH_OR_PERMISSION, ERR_INVALID_INPUT, ERR_RATE_LIMITED, ERR_UNSUPPORTED_CAPABILITY,
};
use ab_tickets_github::{Deps, Session, run_with_limit};
use serde_json::{Value, json};
use support::SharedBuf;
use support::mock_github::{Ev, MockRepo, Shared, fake_transport, lock, shared};

struct T {
    session: Session,
    transport: Arc<FakeGitHubTransport>,
    mock: Shared,
    next_id: i64,
}

fn deps(mock: &Shared, env: &[(&str, &str)]) -> (Deps, Arc<FakeGitHubTransport>) {
    let env: HashMap<String, String> = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let env: Arc<dyn EnvSource> = Arc::new(env);
    let runner = Arc::new(FakeCommandRunner::new());
    // `gh` is not installed in these tests.
    runner.push_error(io::ErrorKind::NotFound, "no gh");
    let transport = fake_transport(mock.clone());
    (
        Deps {
            env,
            runner,
            clock: Arc::new(ManualClock::at_epoch_secs(1_700_000_000)),
            transport: transport.clone(),
            on_fatal: Arc::new(|_| {}),
        },
        transport,
    )
}

fn harness_env(mock: MockRepo, env: &[(&str, &str)]) -> T {
    let mock = shared(mock);
    let (deps, transport) = deps(&mock, env);
    T {
        session: Session::new(deps),
        transport,
        mock,
        next_id: 1,
    }
}

fn harness(mock: MockRepo) -> T {
    harness_env(mock, &[("GITHUB_TOKEN", "test-token")])
}

fn init_params(config: Value) -> Value {
    let mut config = config;
    if config.get("adapter").is_none() {
        config["adapter"] = json!({"repo": "octo/widgets"});
    }
    json!({
        "protocol_version": 1,
        "repo_root": "/nonexistent/repo",
        "base_branch": "main",
        "config": config,
    })
}

impl T {
    fn raw(&mut self, line: &[u8]) -> Option<Value> {
        self.session
            .handle_line(line)
            .map(|l| serde_json::from_str(&l).unwrap())
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let resp = self.raw(line.to_string().as_bytes()).expect("a response");
        assert_eq!(resp["id"], json!(id));
        resp
    }

    #[track_caller]
    fn ok(&mut self, method: &str, params: Value) -> Value {
        let resp = self.call(method, params);
        assert!(resp.get("error").is_none(), "{method}: {resp}");
        resp["result"].clone()
    }

    #[track_caller]
    fn err(&mut self, method: &str, params: Value) -> (i64, String, Value) {
        let resp = self.call(method, params);
        let e = resp
            .get("error")
            .unwrap_or_else(|| panic!("{method}: {resp}"));
        (
            e["code"].as_i64().unwrap(),
            e["message"].as_str().unwrap().to_string(),
            e.get("data").cloned().unwrap_or(Value::Null),
        )
    }

    fn init(&mut self, config: Value) -> Value {
        self.ok("initialize", init_params(config))
    }

    fn requests(&self) -> usize {
        self.transport.request_count()
    }
}

fn create(title: &str, extra: Value) -> Value {
    let mut p = json!({"title": title, "status": "triage"});
    for (k, v) in extra.as_object().unwrap() {
        p[k] = v.clone();
    }
    p
}

#[test]
fn handshake_and_capabilities() {
    let mut t = harness(MockRepo::new());
    let (code, msg, _) = t.err("ticket.list", json!({}));
    assert_eq!(code, -32600);
    assert!(msg.contains("not initialized"), "{msg}");

    let mut p = init_params(json!({}));
    p["protocol_version"] = json!(2);
    let (code, _, _) = t.err("initialize", p);
    assert_eq!(code, -32602);

    let r = t.init(json!({}));
    assert_eq!(r["protocol_version"], 1);
    assert_eq!(r["name"], "github");
    assert_eq!(r["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        r["capabilities"],
        json!({"watch": true, "priority": true, "assignees": true, "blockers": true, "integration_tree": true, "scope": true, "validate": true, "search": true})
    );
    assert_eq!(r["warnings"], json!([]));
    assert_eq!(t.requests(), 0, "initialize performs no HTTP");
}

#[test]
fn initialize_reports_config_problems_as_warnings() {
    let mut t = harness(MockRepo::new());
    let r = t.init(json!({
        "ready_labels": ["autobuild:ready"],
        "ready_assignee": "me",
    }));
    let warnings: Vec<String> = serde_json::from_value(r["warnings"].clone()).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("ready_labels entry `autobuild:ready`"));
    // An invalid configuration never resolves `me` (no HTTP).
    assert!(r.get("authenticated_user").is_none(), "{r}");
    assert_eq!(t.requests(), 0);
}

#[test]
fn initialize_resolves_ready_assignee_me_to_authenticated_user() {
    let mut t = harness(MockRepo::new()); // viewer = octocat
    let r = t.init(json!({"ready_assignee": "me"}));
    assert_eq!(r["authenticated_user"], "octocat", "{r}");
    assert_eq!(r["warnings"], json!([]));
    assert_eq!(lock(&t.mock).requests("GET", "/user").len(), 1);
    assert_eq!(t.requests(), 1, "only GET /user");
}

#[test]
fn initialize_omits_authenticated_user_unless_ready_assignee_is_me() {
    for config in [
        json!({"ready_assignee": "alice"}),
        json!({"create_assignee": "me"}),
        json!({}),
    ] {
        let mut t = harness(MockRepo::new());
        let r = t.init(config.clone());
        assert!(r.get("authenticated_user").is_none(), "{config}: {r}");
        assert_eq!(r["warnings"], json!([]), "{config}");
        assert_eq!(t.requests(), 0, "{config}: initialize performs no HTTP");
    }
}

#[test]
fn initialize_warns_when_me_cannot_be_resolved() {
    let mut mock = MockRepo::new();
    mock.viewer = None; // GET /user -> 404 (e.g. a GitHub App token)
    let mut t = harness(mock);
    let r = t.init(json!({"ready_assignee": "me"}));
    assert!(r.get("authenticated_user").is_none(), "{r}");
    let warnings: Vec<String> = serde_json::from_value(r["warnings"].clone()).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("ready_assignee = \"me\" could not be resolved"),
        "{warnings:?}"
    );
    assert!(warnings[0].contains("literal login"), "{warnings:?}");

    // Missing credentials: the gate fails without HTTP; still only a warning.
    let mut t = harness_env(MockRepo::new(), &[]);
    let r = t.init(json!({"ready_assignee": "me"}));
    assert!(r.get("authenticated_user").is_none(), "{r}");
    assert_eq!(r["warnings"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(t.requests(), 0);
}

#[test]
fn ready_list_after_initialize_uses_memoized_identity() {
    let mut mock = MockRepo::new();
    mock.viewer = Some("alice".into());
    let a = mock.add_open("a", &["autobuild:ready", "groomed"]);
    mock.assign(a, &["alice"]);
    let b = mock.add_open("b", &["autobuild:ready", "groomed"]);
    mock.assign(b, &["ALICE"]);
    let c = mock.add_open("c", &["autobuild:ready", "groomed"]);
    mock.assign(c, &["bob"]);
    let d = mock.add_open("d", &["autobuild:ready", "groomed"]);
    mock.assign(d, &["me"]);
    let mut t = harness(mock);
    let r = t.init(json!({"ready_assignee": "me", "ready_labels": ["groomed"]}));
    assert_eq!(r["authenticated_user"], "alice", "{r}");

    let list = t.ok("ticket.list", json!({"status": "ready"}));
    let mut ids: Vec<String> = list["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    assert_eq!(ids, [format!("#{a}"), format!("#{b}")]);
    assert_eq!(
        lock(&t.mock).requests("GET", "/user").len(),
        1,
        "initialize's GET /user is memoized and reused by the ready listing"
    );
}

#[test]
fn method_level_errors() {
    let mut t = harness(MockRepo::new());
    t.init(json!({}));
    assert_eq!(t.err("ticket.frobnicate", json!({})).0, -32601);
    assert_eq!(
        t.err("ticket.search", json!({})).0,
        -32602,
        "dispatched; `query` is required"
    );
    // A bare session (no output stream) cannot watch; stopping is a no-op.
    let (code, msg, _) = t.err("watch.start", json!({}));
    assert_eq!(code, -32600);
    assert!(msg.contains("stdio server loop"), "{msg}");
    assert_eq!(t.ok("watch.stop", json!({})), json!({"watching": false}));
    for m in ["ticket.add_blocker", "ticket.remove_blocker"] {
        assert_eq!(t.err(m, json!({"id": "#1"})).0, -32602, "{m}");
        assert_eq!(
            t.err(m, json!({"id": "#1", "blocker_id": "#2"})).0,
            -32001,
            "{m}: dispatched; the target is missing"
        );
    }
    assert_eq!(t.err("ticket.get", json!({"id": 5})).0, -32602);
    assert_eq!(
        t.err("ticket.create", json!({"status": "triage"})).0,
        -32602
    );
    assert_eq!(t.err("ticket.list", json!({"status": 3})).0, -32602);
    assert_eq!(
        t.err("ticket.list", json!({"status": "doing"})).0,
        ERR_INVALID_INPUT
    );
    assert_eq!(
        t.err("ticket.get", json!({"id": "o/r#1"})).0,
        ERR_INVALID_INPUT
    );
}

#[test]
fn shutdown_and_notifications() {
    let mut t = harness(MockRepo::new());
    assert!(
        t.raw(br#"{"jsonrpc":"2.0","method":"ticket.list","params":{}}"#)
            .is_none()
    );
    assert!(t.raw(b"   ").is_none());
    let r = t.ok("shutdown", json!({}));
    assert_eq!(r, json!({"ok": true}));
    assert!(t.session.is_shutdown());
}

fn run_lines(input: &[u8], max: usize) -> Vec<Value> {
    let mock = shared(MockRepo::new());
    let (deps, _) = deps(&mock, &[("GITHUB_TOKEN", "test-token")]);
    let out = SharedBuf::new();
    run_with_limit(input, out.clone(), deps, max).unwrap();
    out.lines()
}

#[test]
fn loop_recovers_from_bad_lines() {
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": init_params(json!({}))}).to_string();
    let mut input = Vec::new();
    input.extend_from_slice(format!("{{\"pad\":\"{}\"}}\n", "x".repeat(2000)).as_bytes());
    input.extend_from_slice(b"{not json\n");
    input.extend_from_slice(b"\xff\xfe{}\n");
    input.extend_from_slice(b"[]\n");
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\"}\n");
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":7}\n");
    input.extend_from_slice(b"{\"jsonrpc\":\"1.0\",\"id\":\"x\",\"method\":\"shutdown\"}\n");
    input.extend_from_slice(b"\n");
    input.extend_from_slice(init.as_bytes());
    input.push(b'\n');
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"method\":\"initialize\"}\n");
    input.extend_from_slice(
        b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ticket.list\",\"params\":{}}\r\n",
    );
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"shutdown\"}\n");
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"ticket.list\"}\n");

    let out = run_lines(&input, 1024);
    let codes: Vec<(Value, Option<i64>)> = out
        .iter()
        .map(|r| (r["id"].clone(), r["error"]["code"].as_i64()))
        .collect();
    assert_eq!(
        codes,
        vec![
            (Value::Null, Some(-32700)), // oversized
            (Value::Null, Some(-32700)), // malformed
            (Value::Null, Some(-32700)), // invalid UTF-8
            (Value::Null, Some(-32600)), // []
            (Value::Null, Some(-32600)), // no method
            (json!(7), Some(-32600)),    // id echoed
            (json!("x"), Some(-32600)),  // wrong jsonrpc version
            (json!(1), None),            // initialize
            (json!(2), None),            // ticket.list
            (json!(3), None),            // shutdown; id 4 is never answered
        ],
        "{out:#?}"
    );
    assert!(
        out[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("1024-byte cap")
    );
}

#[test]
fn loop_exits_cleanly_on_eof_and_partial_last_line() {
    let out = run_lines(
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"shutdown\"}",
        1024,
    );
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["result"], json!({"ok": true}));
    assert!(run_lines(b"", 1024).is_empty());
}

#[test]
fn rate_limited_call_carries_retry_after() {
    let mut mock = MockRepo::new();
    // The listing's first request (the GraphQL issue listing).
    mock.force_with_headers(
        "POST",
        "/graphql",
        1,
        429,
        vec![("retry-after".into(), "30".into())],
    );
    let mut t = harness(mock);
    t.init(json!({}));
    let (code, _, data) = t.err("ticket.list", json!({}));
    assert_eq!(code, ERR_RATE_LIMITED);
    assert_eq!(data["retry_after_seconds"], 30);
    // The cooldown is enforced locally: no second request is sent.
    let before = t.requests();
    let (code, _, data) = t.err("ticket.get", json!({"id": "#1"}));
    assert_eq!(code, ERR_RATE_LIMITED);
    assert_eq!(data["retry_after_seconds"], 30);
    assert_eq!(t.requests(), before);
}

#[test]
fn rate_limit_during_reopen_check_fails_the_list() {
    let mut mock = MockRepo::new();
    mock.add_issue_with(
        "reopened",
        "open",
        Some("reopened"),
        &["autobuild:ready"],
        vec![Ev::Labeled("autobuild:ready".into()), Ev::Reopened],
    );
    // GraphQL request 1 is the issue listing; 2 is the reopen timeline.
    mock.force_with_headers(
        "POST",
        "/graphql",
        2,
        403,
        vec![("retry-after".into(), "12".into())],
    );
    let mut t = harness(mock);
    t.init(json!({}));
    let (code, _, data) = t.err("ticket.list", json!({}));
    assert_eq!(code, ERR_RATE_LIMITED);
    assert_eq!(data["retry_after_seconds"], 12);
    assert_eq!(lock(&t.mock).timeline_graphql_calls(), 1);
    assert!(lock(&t.mock).writes().is_empty());
}

#[test]
fn missing_credentials_are_auth_errors_without_http() {
    let mut t = harness_env(MockRepo::new(), &[]);
    t.init(json!({}));
    for (m, p) in [
        ("ticket.list", json!({})),
        ("ticket.get", json!({"id": "#1"})),
        ("ticket.create", create("x", json!({}))),
        ("ticket.update", json!({"id": "#1", "title": "y"})),
    ] {
        let (code, msg, _) = t.err(m, p);
        assert_eq!(code, ERR_AUTH_OR_PERMISSION, "{m}");
        assert!(msg.contains("gh auth login"), "{msg}");
    }
    assert_eq!(t.requests(), 0);
    let v = t.ok("ticket.validate", json!({}));
    assert_eq!(v["ok"], false);
    assert!(
        v["errors"][0]
            .as_str()
            .unwrap()
            .contains("GITHUB_TOKEN / GH_TOKEN")
    );
    assert_eq!(t.requests(), 0);
}

#[test]
fn unresolvable_repo_is_invalid_input_without_http() {
    let mut t = harness(MockRepo::new());
    t.init(json!({"adapter": {"repo": "not-a-slug"}}));
    let (code, msg, _) = t.err("ticket.list", json!({}));
    assert_eq!(code, ERR_INVALID_INPUT);
    assert!(msg.contains("owner/name"), "{msg}");
    assert_eq!(t.requests(), 0);
}

#[test]
fn create_refusals_happen_before_http() {
    let mut t = harness(MockRepo::new());
    t.init(json!({}));
    for (extra, needle) in [
        (json!({"title": "   "}), "title"),
        (json!({"status": "doing"}), "status"),
        (json!({"labels": ["bug", "autobuild:ready"]}), "reserved"),
        (json!({"labels": ["Priority:High"]}), "--priority"),
        (json!({"labels": ["NODE"]}), "--kind node"),
        (json!({"labels": ["node"], "kind": "work"}), "--kind node"),
        (json!({"priority": "p1"}), "priority"),
        (json!({"kind": "epic"}), "kind"),
        (json!({"assignees": ["-bad"]}), "login"),
        (
            json!({"blocked_by": ["other/repo#7"]}),
            "cross-repository blockers",
        ),
        (json!({"blocked_by": ["o/#7"]}), "invalid issue reference"),
        (json!({"blocked_by": ["#0"]}), "invalid GitHub ticket id"),
        (
            json!({"parent_id": "other/repo#5"}),
            "cross-repository parents",
        ),
        (json!({"parent_id": "x/y#"}), "invalid issue reference"),
    ] {
        let (code, msg, _) = t.err("ticket.create", create("x", extra.clone()));
        assert_eq!(code, ERR_INVALID_INPUT, "{extra}: {msg}");
        assert!(msg.contains(needle), "{extra}: {msg}");
    }
    let (code, msg, _) = t.err(
        "ticket.create",
        create("x", json!({"target_branch": "release"})),
    );
    assert_eq!(code, ERR_UNSUPPORTED_CAPABILITY);
    assert!(msg.contains("target_branch"), "{msg}");
    assert_eq!(t.requests(), 0, "no transport request of any method");

    let r = t.ok(
        "ticket.create",
        create(
            "ok",
            json!({
                "blocked_by": [], "assignees": [], "labels": [],
                "priority": "normal", "kind": "work", "target_branch": "main",
            }),
        ),
    );
    assert_eq!(r["ticket"]["id"], "#1");
    assert_eq!(r["ticket"]["status"], "triage");
    assert_eq!(r["ticket"]["priority"], "normal");
    assert_eq!(r["ticket"]["kind"], "work");
}

#[test]
fn update_refusals_and_accepted_noops() {
    let mut mock = MockRepo::new();
    mock.add_open("one", &["bug"]);
    let mut t = harness(mock);
    t.init(json!({}));
    for p in [
        json!({"id": "#1", "title": " "}),
        json!({"id": "#1", "status": "doing"}),
        json!({"id": "#1", "labels": ["AUTOBUILD:icebox"]}),
        json!({"id": "#1", "labels": ["priority:low"]}),
        json!({"id": "#1", "labels": ["Node"]}),
        json!({"id": "#1", "priority": "high!"}),
        json!({"id": "#1", "kind": "epic"}),
        json!({"id": "#1", "assignees": ["a b"]}),
        json!({"id": "#1", "parent_id": "#1"}),
        json!({"id": "#1", "parent_id": "other/repo#3"}),
        json!({"id": "nope"}),
    ] {
        assert_eq!(
            t.err("ticket.update", p.clone()).0,
            ERR_INVALID_INPUT,
            "{p}"
        );
    }
    assert_eq!(
        t.err(
            "ticket.update",
            json!({"id": "#1", "target_branch": "release"})
        )
        .0,
        ERR_UNSUPPORTED_CAPABILITY
    );
    assert_eq!(t.requests(), 0);

    let r = t.ok(
        "ticket.update",
        json!({"id": "1", "assignees": [], "parent_id": null, "priority": "normal", "kind": "work", "target_branch": "main"}),
    );
    assert_eq!(r["ticket"]["status"], "triage");
    assert!(
        lock(&t.mock).writes().is_empty(),
        "accepted no-ops write nothing"
    );
    assert_eq!(
        t.err("ticket.update", json!({"id": "#99", "title": "x"})).0,
        -32001
    );
}

fn assert_config_gate(config: Value, needle: &str) {
    let mut mock = MockRepo::new();
    mock.add_open("plain", &["bug"]);
    // A stale reopened issue: a list/get would otherwise heal it.
    mock.add_issue_with(
        "stale",
        "open",
        Some("reopened"),
        &["autobuild:ready"],
        vec![Ev::Labeled("autobuild:ready".into()), Ev::Reopened],
    );
    let mut t = harness(mock);
    let init = t.init(config.clone());
    assert!(
        init["warnings"].to_string().contains(needle),
        "{config}: {init}"
    );
    for (m, p) in [
        ("ticket.list", json!({})),
        ("ticket.list", json!({"include_closed": true})),
        ("ticket.get", json!({"id": "#1"})),
        ("ticket.get", json!({"id": "#2"})),
        ("ticket.create", create("x", json!({}))),
        ("ticket.update", json!({"id": "#1", "title": "y"})),
        ("ticket.update", json!({"id": "#2", "status": "ready"})),
    ] {
        let (code, msg, _) = t.err(m, p.clone());
        assert_eq!(code, ERR_INVALID_INPUT, "{config} {m} {p}");
        assert!(msg.contains(needle), "{msg}");
    }
    assert_eq!(
        t.requests(),
        0,
        "{config}: no transport request of any method"
    );
    let v = t.ok("ticket.validate", json!({}));
    assert_eq!(v["ok"], false);
    assert!(v["errors"].to_string().contains(needle), "{v}");
    let m = lock(&t.mock);
    assert!(m.writes().is_empty());
    assert_eq!(m.issue(2).labels, vec!["autobuild:ready".to_string()]);
}

#[test]
fn b1_reserved_ready_labels_block_everything_but_validate() {
    assert_config_gate(
        json!({"ready_labels": ["Autobuild:Ready"]}),
        "ready_labels entry `Autobuild:Ready`",
    );
}

#[test]
fn b1_reserved_create_labels_block_everything_but_validate() {
    assert_config_gate(
        json!({"create_labels": ["autobuild:icebox"]}),
        "create_labels entry `autobuild:icebox`",
    );
}

#[test]
fn b1_bad_state_labels_block_everything_but_validate() {
    assert_config_gate(
        json!({"adapter": {"repo": "octo/widgets", "state_labels": {"ready": "x", "icebox": "autobuild:X"}}}),
        "distinct",
    );
    assert_config_gate(
        json!({"adapter": {"repo": "octo/widgets", "state_labels": {"done": "finished"}}}),
        "unknown key `done`",
    );
}

#[test]
fn get_pr_and_missing_issue() {
    let mut mock = MockRepo::new();
    mock.add_pr("a pr");
    let mut t = harness(mock);
    t.init(json!({}));
    let r = t.ok("ticket.get", json!({"id": "#1"}));
    assert_eq!(r["ticket"], Value::Null);
    assert_eq!(r["diagnostics"], json!(["#1 is a pull request"]));
    assert_eq!(r["resolved_id"], "#1");
    let r = t.ok("ticket.get", json!({"id": "#404"}));
    assert_eq!(r["ticket"], Value::Null);
    assert_eq!(r["diagnostics"], json!([]));
    assert_eq!(r["resolved_id"], "#404");
    // A bare number resolves to the canonical `#N` form even when missing (T-43).
    let r = t.ok("ticket.get", json!({"id": "999"}));
    assert_eq!(r["ticket"], Value::Null);
    assert_eq!(r["resolved_id"], "#999");
    assert_eq!(
        t.err("ticket.update", json!({"id": "#1", "title": "x"})).0,
        -32001
    );
}

#[test]
fn multibyte_ids_are_invalid_input_without_http_and_session_survives() {
    let mut mock = MockRepo::new();
    mock.add_open("one", &["bug"]);
    let mut t = harness(mock);
    t.init(json!({}));
    // Each of these once panicked by slicing the id at byte 3 mid-character.
    for raw in ["💥", "éé", "ééé", "gh💥", "g💥", "gh#💥", "#💥", "#４２"] {
        let (code, msg, _) = t.err("ticket.get", json!({"id": raw}));
        assert_eq!(code, ERR_INVALID_INPUT, "get {raw}: {msg}");
        assert!(msg.contains("invalid GitHub ticket id"), "{msg}");
        let (code, msg, _) = t.err("ticket.update", json!({"id": raw, "title": "x"}));
        assert_eq!(code, ERR_INVALID_INPUT, "update {raw}: {msg}");
    }
    assert_eq!(t.requests(), 0, "invalid ids never reach GitHub");
    assert!(lock(&t.mock).writes().is_empty());

    // The same session keeps serving requests.
    let r = t.ok("ticket.get", json!({"id": "#1"}));
    assert_eq!(r["ticket"]["id"], "#1");
    let r = t.ok("ticket.get", json!({"id": "gh#1"}));
    assert_eq!(r["ticket"]["id"], "#1");
    assert_eq!(r["resolved_id"], "#1");
    let r = t.ok("ticket.update", json!({"id": "gh#1", "title": "renamed"}));
    assert_eq!(r["ticket"]["title"], "renamed");
}

#[test]
fn loop_survives_multibyte_ids() {
    let line = |id: i64, method: &str, params: Value| {
        let mut l =
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
        l.push('\n');
        l
    };
    let input = [
        line(1, "initialize", init_params(json!({}))),
        line(2, "ticket.get", json!({"id": "💥"})),
        line(3, "ticket.update", json!({"id": "éé", "title": "x"})),
        line(4, "shutdown", json!({})),
    ]
    .concat();
    let out = run_lines(input.as_bytes(), 1024 * 1024);
    let codes: Vec<(Value, Option<i64>)> = out
        .iter()
        .map(|r| (r["id"].clone(), r["error"]["code"].as_i64()))
        .collect();
    assert_eq!(
        codes,
        vec![
            (json!(1), None),
            (json!(2), Some(ERR_INVALID_INPUT)),
            (json!(3), Some(ERR_INVALID_INPUT)),
            (json!(4), None),
        ],
        "{out:#?}"
    );
}

#[test]
fn list_paginates_past_one_page() {
    let mut mock = MockRepo::new();
    for i in 0..230 {
        mock.add_open(&format!("issue {i}"), &[]);
    }
    let mut t = harness(mock);
    t.init(json!({}));
    let r = t.ok("ticket.list", json!({}));
    assert_eq!(r["tickets"].as_array().unwrap().len(), 230);
    let m = lock(&t.mock);
    assert_eq!(m.issue_list_graphql_calls(), 3, "100 issues per page");
    let cursors: Vec<Value> = m
        .issue_list_variables()
        .iter()
        .map(|v| v["cursor"].clone())
        .collect();
    assert_eq!(cursors, [Value::Null, json!("c:100"), json!("c:200")]);
    assert!(
        m.requests("GET", "/issues")
            .iter()
            .all(|g| g.path != "/repos/octo/widgets/issues"),
        "no REST listing"
    );
}
