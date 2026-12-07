//! T-26 primitives over the in-process session and the stateful mock:
//! priority labels, native assignees, native blockers and the sub-issue
//! integration tree. Test names carry the plan's IDs (P*, A*, B*, N*, U*, W*).
//! Every refusal asserts zero writes; pure refusals assert zero requests.

mod support;

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, MutexGuard};

use ab_github::EnvSource;
use ab_github::testing::{FakeCommandRunner, FakeGitHubTransport, ManualClock};
use ab_ticket_protocol::{
    ERR_AUTH_OR_PERMISSION, ERR_INVALID_INPUT, ERR_NOT_FOUND, ERR_RATE_LIMITED, ERR_UPSTREAM_ERROR,
};
use ab_tickets_github::{Deps, Session};
use serde_json::{Value, json};
use support::mock_github::{Ev, MockRepo, Shared, fake_transport, foreign, local, lock, shared};

struct T {
    session: Session,
    transport: Arc<FakeGitHubTransport>,
    mock: Shared,
    next_id: i64,
}

fn harness(mock: MockRepo) -> T {
    let mock = shared(mock);
    let env: HashMap<String, String> =
        HashMap::from([("GITHUB_TOKEN".to_string(), "test-token".to_string())]);
    let env: Arc<dyn EnvSource> = Arc::new(env);
    let runner = Arc::new(FakeCommandRunner::new());
    runner.push_error(io::ErrorKind::NotFound, "no gh");
    let transport = fake_transport(mock.clone());
    let deps = Deps {
        env,
        runner,
        clock: Arc::new(ManualClock::at_epoch_secs(1_700_000_000)),
        transport: transport.clone(),
        on_fatal: Arc::new(|_| {}),
    };
    T {
        session: Session::new(deps),
        transport,
        mock,
        next_id: 1,
    }
}

/// A harness already initialized with `config` (`adapter.repo` defaulted).
fn started(mock: MockRepo, config: Value) -> T {
    let mut t = harness(mock);
    let mut config = config;
    if config.get("adapter").is_none() {
        config["adapter"] = json!({"repo": "octo/widgets"});
    }
    t.ok(
        "initialize",
        json!({"protocol_version": 1, "repo_root": "/nonexistent", "base_branch": "main", "config": config}),
    );
    t
}

fn start(mock: MockRepo) -> T {
    started(mock, json!({}))
}

impl T {
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let out = self
            .session
            .handle_line(line.to_string().as_bytes())
            .expect("a response");
        serde_json::from_str(&out).unwrap()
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
            .unwrap_or_else(|| panic!("{method}: expected an error: {resp}"));
        (
            e["code"].as_i64().unwrap(),
            e["message"].as_str().unwrap().to_string(),
            e.get("data").cloned().unwrap_or(Value::Null),
        )
    }

    fn m(&self) -> MutexGuard<'_, support::mock_github::MockRepo> {
        lock(&self.mock)
    }

    fn writes(&self) -> usize {
        self.m().writes().len()
    }

    fn log(&self) -> Vec<String> {
        self.m().request_log()
    }

    fn clear_log(&self) {
        self.m().log.clear();
    }

    fn get(&mut self, id: &str) -> Value {
        self.ok("ticket.get", json!({"id": id}))["ticket"].clone()
    }

    fn update(&mut self, p: Value) -> Value {
        self.ok("ticket.update", p)["ticket"].clone()
    }

    fn create(&mut self, p: Value) -> Value {
        let mut base = json!({"title": "new", "status": "triage"});
        for (k, v) in p.as_object().unwrap() {
            base[k] = v.clone();
        }
        self.ok("ticket.create", base)["ticket"].clone()
    }

    fn create_err(&mut self, p: Value) -> (i64, String, Value) {
        let mut base = json!({"title": "new", "status": "triage"});
        for (k, v) in p.as_object().unwrap() {
            base[k] = v.clone();
        }
        self.err("ticket.create", base)
    }

    /// Asserts `code`, a message containing `needle`, and zero writes.
    #[track_caller]
    fn refused(&mut self, method: &str, p: Value, code: i64, needle: &str) {
        let before = self.writes();
        let (c, msg, _) = self.err(method, p.clone());
        assert_eq!(c, code, "{method} {p}: {msg}");
        assert!(msg.contains(needle), "{method} {p}: {msg}");
        assert_eq!(self.writes(), before, "{method} {p}: wrote");
    }

    fn requests(&self) -> usize {
        self.transport.request_count()
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn labels(t: &T, n: u64) -> Vec<String> {
    t.m().issue(n).labels.clone()
}

fn stale(m: &mut MockRepo, extra: &[&str]) -> u64 {
    let mut all = vec!["bug", "autobuild:ready"];
    all.extend_from_slice(extra);
    m.add_issue_with(
        "stale",
        "open",
        Some("reopened"),
        &all,
        vec![
            Ev::Labeled("bug".into()),
            Ev::Labeled("autobuild:ready".into()),
            Ev::Reopened,
        ],
    )
}

fn position(log: &[String], entry: &str) -> usize {
    log.iter()
        .position(|l| l == entry)
        .unwrap_or_else(|| panic!("`{entry}` not in {log:#?}"))
}

// ===================================================================
// Priority
// ===================================================================

#[test]
fn p1_p2_priority_reads() {
    let mut m = MockRepo::new();
    m.add_open("high", &["priority:high", "bug"]);
    m.add_open("urgent", &["Priority:URGENT"]);
    m.add_open("dupes", &["priority:low", "priority:urgent"]);
    m.add_open("unknown", &["priority:p1", "x"]);
    let mut t = start(m);
    let r = t.ok("ticket.list", json!({}));
    let got: Vec<(String, Value)> = r["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["priority"].as_str().unwrap().to_string(),
                t["labels"].clone(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            ("high".into(), json!(["bug"])),
            ("urgent".into(), json!([])),
            ("urgent".into(), json!([])),
            ("normal".into(), json!(["x"])),
        ]
    );
    assert_eq!(t.writes(), 0);
}

#[test]
fn p3_create_with_priority() {
    let mut t = start(MockRepo::new());
    let tk = t.create(json!({"priority": "high", "labels": ["bug"]}));
    assert_eq!(tk["priority"], "high");
    assert_eq!(tk["labels"], json!(["bug"]));
    assert_eq!(labels(&t, 1), s(&["bug", "priority:high"]));
    assert!(t.m().logged("POST /labels"));
    let created: Vec<String> = t
        .m()
        .requests("POST", "/labels")
        .into_iter()
        .map(|l| l.body.unwrap()["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(created, s(&["bug", "priority:high"]));

    let tk = t.create(json!({"priority": "normal"}));
    assert_eq!(tk["priority"], "normal");
    assert!(labels(&t, 2).is_empty());
}

#[test]
fn p4_p5_priority_and_label_updates_preserve_each_other() {
    let mut m = MockRepo::new();
    m.add_open(
        "x",
        &["bug", "autobuild:ready", "priority:low", "priority:urgent"],
    );
    let mut t = start(m);
    let tk = t.update(json!({"id": "#1", "priority": "high"}));
    assert_eq!(tk["priority"], "high");
    assert_eq!(tk["status"], "ready");
    assert_eq!(
        labels(&t, 1),
        s(&["bug", "priority:high", "autobuild:ready"])
    );

    // Same priority: no PATCH.
    let before = t.m().requests("PATCH", "/issues/1").len();
    t.update(json!({"id": "#1", "priority": "high"}));
    assert_eq!(t.m().requests("PATCH", "/issues/1").len(), before);

    // Labels-only keeps the priority label.
    let tk = t.update(json!({"id": "#1", "labels": ["docs"]}));
    assert_eq!(tk["priority"], "high");
    assert_eq!(
        labels(&t, 1),
        s(&["docs", "priority:high", "autobuild:ready"])
    );

    // Normal strips every priority label.
    let tk = t.update(json!({"id": "#1", "priority": "normal"}));
    assert_eq!(tk["priority"], "normal");
    assert_eq!(labels(&t, 1), s(&["docs", "autobuild:ready"]));
}

#[test]
fn p6_priority_in_config_label_gates_blocks_operations() {
    for key in ["create_labels", "ready_labels"] {
        let mut t = started(MockRepo::new(), json!({ key: ["priority:high"] }));
        let (code, msg, _) = t.err("ticket.list", json!({}));
        assert_eq!(code, ERR_INVALID_INPUT, "{key}");
        assert!(msg.contains("`priority:`"), "{msg}");
        let v = t.ok("ticket.validate", json!({}));
        assert_eq!(v["ok"], false);
        assert_eq!(t.writes(), 0);
    }
}

// ===================================================================
// Assignees
// ===================================================================

#[test]
fn a1_reads_assignees() {
    let mut m = MockRepo::new();
    m.add_open("x", &[]);
    m.assign(1, &["alice", "Alice", "bob"]);
    let mut t = start(m);
    assert_eq!(t.get("#1")["assignees"], json!(["alice", "bob"]));
}

#[test]
fn a2_me_resolution_is_memoized() {
    let mut t = start(MockRepo::new());
    let tk = t.create(json!({"assignees": ["me"]}));
    assert_eq!(tk["assignees"], json!(["octocat"]));
    let post = t.m().requests("POST", "/repos/octo/widgets/issues");
    assert_eq!(
        post[0].body.as_ref().unwrap()["assignees"],
        json!(["octocat"])
    );
    let tk = t.create(json!({"assignees": ["me"]}));
    assert_eq!(tk["assignees"], json!(["octocat"]));
    t.update(json!({"id": "#1", "assignees": ["me", "octocat"]}));
    let log = t.log();
    assert_eq!(log.iter().filter(|l| *l == "GET /user").count(), 1);
    assert_eq!(
        log.iter()
            .filter(|l| *l == "GET /assignees/octocat")
            .count(),
        1
    );
}

#[test]
fn a3_dedupe_unassignable_form_and_cap() {
    let mut m = MockRepo::new();
    m.add_open("x", &[]);
    m.assignable.push("alice".into());
    let mut t = start(m);
    let tk = t.update(json!({"id": "#1", "assignees": ["alice", "ALICE", "me"]}));
    assert_eq!(tk["assignees"], json!(["alice", "octocat"]));
    assert_eq!(t.m().issue(1).assignees, s(&["alice", "octocat"]));

    t.refused(
        "ticket.update",
        json!({"id": "#1", "assignees": ["bob"]}),
        ERR_INVALID_INPUT,
        "`bob` cannot be assigned issues in octo/widgets",
    );
    let before = t.requests();
    t.refused(
        "ticket.update",
        json!({"id": "#1", "assignees": ["not valid"]}),
        ERR_INVALID_INPUT,
        "invalid GitHub login",
    );
    assert_eq!(t.requests(), before, "a malformed login sends nothing");
    let many: Vec<String> = (0..11).map(|i| format!("u{i}")).collect();
    t.refused(
        "ticket.update",
        json!({"id": "#1", "assignees": many}),
        ERR_INVALID_INPUT,
        "at most 10 assignees",
    );
}

#[test]
fn a4_dropped_assignees_are_auth_errors() {
    let mut m = MockRepo::new();
    m.add_open("x", &[]);
    m.drop_assignee_writes = true;
    let mut t = start(m);
    let (code, msg, _) = t.create_err(json!({"assignees": ["octocat"]}));
    assert_eq!(code, ERR_AUTH_OR_PERMISSION);
    assert!(
        msg.contains("dropped assignee(s) octocat on #2")
            && msg.contains("https://github.com/octo/widgets/issues/2"),
        "{msg}"
    );
    let (code, msg, _) = t.err(
        "ticket.update",
        json!({"id": "#1", "assignees": ["octocat"]}),
    );
    assert_eq!(code, ERR_AUTH_OR_PERMISSION);
    assert!(msg.contains("dropped assignee(s) octocat on #1"), "{msg}");
}

#[test]
fn a4b_ignored_clear_is_auth_error() {
    let mut m = MockRepo::new();
    m.add_open("x", &[]);
    m.assign(1, &["octocat"]);
    m.drop_assignee_writes = true;
    let mut t = start(m);
    let (code, msg, _) = t.err("ticket.update", json!({"id": "#1", "assignees": []}));
    assert_eq!(code, ERR_AUTH_OR_PERMISSION);
    assert!(
        msg.contains("did not remove assignee(s) octocat on #1")
            && msg.contains("https://github.com/octo/widgets/issues/1"),
        "{msg}"
    );
    let p = t.m().requests("PATCH", "/issues/1");
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].body, Some(json!({"assignees": []})));
}

#[test]
fn a4c_ignored_subset_replacement_is_auth_error() {
    let mut m = MockRepo::new();
    m.assignable
        .extend(["alice".to_string(), "bob".to_string()]);
    m.add_open("x", &[]);
    m.assign(1, &["alice", "bob"]);
    m.drop_assignee_writes = true;
    let mut t = start(m);
    let (code, msg, _) = t.err("ticket.update", json!({"id": "#1", "assignees": ["alice"]}));
    assert_eq!(code, ERR_AUTH_OR_PERMISSION);
    assert!(
        msg.contains("did not remove assignee(s) bob on #1"),
        "{msg}"
    );
    assert!(!msg.contains("dropped"), "{msg}");

    // A replacement that neither adds nor removes as asked names both sides.
    let (code, msg, _) = t.err(
        "ticket.update",
        json!({"id": "#1", "assignees": ["octocat"]}),
    );
    assert_eq!(code, ERR_AUTH_OR_PERMISSION);
    assert!(
        msg.contains("dropped assignee(s) octocat and did not remove assignee(s) alice, bob on #1"),
        "{msg}"
    );
}

#[test]
fn a5_me_failures() {
    let mut m = MockRepo::new();
    m.viewer = None;
    let mut t = start(m);
    let (code, msg, _) = t.create_err(json!({"assignees": ["me"]}));
    assert_eq!(code, ERR_INVALID_INPUT);
    assert!(msg.contains("no GitHub user"), "{msg}");

    let mut m = MockRepo::new();
    m.force_exact("GET", "/user", 1, 403);
    let mut t = start(m);
    assert_eq!(
        t.create_err(json!({"assignees": ["me"]})).0,
        ERR_INVALID_INPUT
    );
    assert_eq!(t.writes(), 0);

    let mut m = MockRepo::new();
    m.force_with_headers(
        "GET",
        "/user",
        1,
        429,
        vec![("retry-after".into(), "30".into())],
    );
    let mut t = start(m);
    let (code, _, data) = t.create_err(json!({"assignees": ["me"]}));
    assert_eq!(code, ERR_RATE_LIMITED);
    assert_eq!(data["retry_after_seconds"], 30);
    assert_eq!(t.writes(), 0);

    let mut m = MockRepo::new();
    m.force_exact("GET", "/user", 1, 401);
    let mut t = start(m);
    assert_eq!(
        t.create_err(json!({"assignees": ["me"]})).0,
        ERR_AUTH_OR_PERMISSION
    );
}

#[test]
fn a6_create_assignee_default() {
    let mut m = MockRepo::new();
    m.assignable.push("alice".into());
    let mut t = started(m, json!({"create_assignee": "me"}));
    assert_eq!(t.create(json!({}))["assignees"], json!(["octocat"]));
    assert_eq!(
        t.create(json!({"assignees": ["alice"]}))["assignees"],
        json!(["alice"])
    );
}

#[test]
fn a7_clear_and_same_set() {
    let mut m = MockRepo::new();
    m.add_open("x", &["bug"]);
    m.assign(1, &["octocat"]);
    let mut t = start(m);
    t.update(json!({"id": "#1", "assignees": ["OCTOCAT"]}));
    assert_eq!(t.writes(), 0, "same set: no PATCH");
    let tk = t.update(json!({"id": "#1", "assignees": []}));
    assert_eq!(tk["assignees"], json!([]));
    let p = t.m().requests("PATCH", "/issues/1");
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].body, Some(json!({"assignees": []})));
}

#[test]
fn a8_validate_assignee_settings() {
    let mut m = MockRepo::new();
    m.assignable.push("alice".into());
    let mut t = started(
        m,
        json!({"create_assignee": "me", "ready_assignee": "alice"}),
    );
    let v = t.ok("ticket.validate", json!({}));
    assert_eq!(v["ok"], true, "{v}");

    let mut t = started(MockRepo::new(), json!({"ready_assignee": "ghost"}));
    let v = t.ok("ticket.validate", json!({}));
    assert_eq!(v["ok"], false);
    assert!(
        v["errors"][0]
            .as_str()
            .unwrap()
            .contains("ready_assignee `ghost` cannot be assigned issues in octo/widgets"),
        "{v}"
    );

    let mut m = MockRepo::new();
    m.viewer = None;
    let mut t = started(m, json!({"create_assignee": "me"}));
    let v = t.ok("ticket.validate", json!({}));
    assert_eq!(v["ok"], false);
    assert!(
        v["errors"][0]
            .as_str()
            .unwrap()
            .contains("cannot be resolved"),
        "{v}"
    );

    // `ready_assignee = "me"` is resolved at initialize (InitializeResult.authenticated_user,
    // tickets.md §3.1): validation no longer warns that it is compared literally.
    let mut t = started(MockRepo::new(), json!({"ready_assignee": "me"}));
    let v = t.ok("ticket.validate", json!({}));
    assert_eq!(v["ok"], true, "{v}");
    assert!(!v["warnings"].to_string().contains("literally"), "{v}");
    assert!(!v["warnings"].to_string().contains("ready_assignee"), "{v}");

    let mut t = started(MockRepo::new(), json!({"create_assignee": "bad login"}));
    let v = t.ok("ticket.validate", json!({}));
    assert_eq!(v["ok"], false);
    assert!(v["errors"].to_string().contains("create_assignee"), "{v}");
    assert_eq!(t.err("ticket.list", json!({})).0, ERR_INVALID_INPUT);
}

#[test]
fn a9_ready_assignee_filter_and_diagnostics() {
    let mut m = MockRepo::new();
    for i in 0..12 {
        m.add_open(&format!("unassigned {i}"), &["autobuild:ready", "groomed"]);
    }
    let mine = m.add_open("mine", &["autobuild:ready", "groomed"]);
    m.assign(mine, &["OctoCat"]);
    let theirs = m.add_open("theirs", &["autobuild:ready", "groomed"]);
    m.assign(theirs, &["bob"]);
    m.add_open("ungroomed", &["autobuild:ready"]);
    m.add_open("triage", &[]);
    let mut t = started(
        m,
        json!({"ready_assignee": "me", "ready_labels": ["groomed"]}),
    );
    let r = t.ok("ticket.list", json!({"status": "ready"}));
    let ids: Vec<&str> = r["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["#13"]);
    let d: Vec<String> = serde_json::from_value(r["diagnostics"].clone()).unwrap();
    assert_eq!(d.len(), 11, "{d:#?}");
    assert!(d[0].starts_with("github #1: ready but unassigned"), "{d:?}");
    assert!(d[0].contains("(`me`)"));
    assert_eq!(d[10], "github: 2 more ready issues are unassigned");
    assert!(!d.iter().any(|x| x.contains("#14") || x.contains("#15")));

    let all = t.ok("ticket.list", json!({}));
    assert_eq!(
        all["tickets"].as_array().unwrap().len(),
        16,
        "unfiltered stays complete"
    );
    assert_eq!(all["diagnostics"].as_array().unwrap().len(), 11);
    let ice = t.ok("ticket.list", json!({"status": "icebox"}));
    assert!(ice["diagnostics"].as_array().unwrap().is_empty());
}

// ===================================================================
// Blockers
// ===================================================================

#[test]
fn b1_b2_b3_blocker_resolution() {
    let mut m = MockRepo::new();
    let open = m.add_open("open", &[]);
    let done = m.add_closed("done", Some("completed"), &[]);
    let null = m.add_closed("null", None, &[]);
    let np = m.add_closed("not planned", Some("not_planned"), &[]);
    let dup = m.add_closed("dup", Some("duplicate"), &[]);
    let f = m.add_foreign("other/repo", 7, "foreign", "closed", Some("completed"));
    let target = m.add_open("target", &[]);
    for b in [open, done, null, np, dup] {
        m.add_blocker_edge(target, local(b));
    }
    m.add_blocker_edge(target, f);
    let only_done = m.add_open("only done", &[]);
    m.add_blocker_edge(only_done, local(done));
    let mut t = start(m);
    let tk = t.get("#6");
    assert_eq!(
        tk["blocked_by"],
        json!(["#1", "#2", "#3", "#4", "#5", "other/repo#7"])
    );
    assert_eq!(
        tk["unresolved_blockers"],
        json!(["#1", "#4", "#5", "other/repo#7"])
    );
    assert_eq!(tk["blockers_resolved"], false);
    let tk = t.get("#7");
    assert_eq!(tk["blocked_by"], json!(["#2"]));
    assert_eq!(tk["blockers_resolved"], true);
}

#[test]
fn b3a_blocker_repository_fallbacks_fail_closed() {
    let mut m = MockRepo::new();
    m.add_open("fine", &[]);
    let f = m.add_foreign("other/repo", 7, "foreign", "closed", Some("completed"));
    m.get_mut(&f).unwrap().omit_repository_url = true;
    let a = m.add_open("via url", &[]);
    m.add_blocker_edge(a, f);
    let anon = m.add_open("anon blocker", &[]);
    m.issue_mut(anon).omit_all_repo_urls = true;
    let b = m.add_open("blocked by anon", &[]);
    m.add_blocker_edge(b, local(anon));
    // The REST listing path (GraphQL blockers always name their repository):
    // a schema-unsupported `AbIssueList` falls back to REST plus per-issue
    // dependency reads.
    m.queue_issue_list_reply(
        200,
        json!({"errors": [{"extensions": {"code": "undefinedField"}, "message": "Field 'blockedBy' doesn't exist on type 'Issue'"}]}),
    );
    let mut t = start(m);
    let tk = t.get("#2");
    assert_eq!(tk["blocked_by"], json!(["other/repo#7"]));
    assert_eq!(tk["blockers_resolved"], false);

    let r = t.ok("ticket.list", json!({}));
    let ids: Vec<&str> = r["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["#1", "#2", "#3"], "#4 is omitted, never unblocked");
    assert!(
        r["diagnostics"][0].as_str().unwrap().contains(
            "github #4: could not read relations: github #4: blocker without a repository reference"
        ),
        "{r}"
    );
    let (code, msg, _) = t.err("ticket.get", json!({"id": "#4"}));
    assert_eq!(code, ERR_UPSTREAM_ERROR);
    assert!(msg.contains("blocker without a repository reference"));
}

#[test]
fn b4_dependency_pagination() {
    let mut m = MockRepo::new();
    for i in 0..101 {
        m.add_open(&format!("b{i}"), &[]);
    }
    let target = m.add_open("target", &[]);
    for b in 1..=101 {
        m.add_blocker_edge(target, local(b));
    }
    let mut t = start(m);
    let tk = t.get("#102");
    assert_eq!(tk["blocked_by"].as_array().unwrap().len(), 101);
    assert_eq!(
        t.m()
            .requests("GET", "/issues/102/dependencies/blocked_by")
            .len(),
        2
    );
}

#[test]
fn b5_b5a_hydration_failures_in_lists() {
    // #2's blocker is hidden from the token (a `null` GraphQL node), so the
    // listing reads its dependencies over REST.
    let build = || {
        let mut m = MockRepo::new();
        m.add_open("a", &[]);
        m.add_open("b", &[]);
        m.add_open("c", &[]);
        m.add_blocker_edge(2, local(1));
        m.null_blocker_nodes.push((2, local(1)));
        m
    };
    let mut m = build();
    m.force("GET", "/issues/2/dependencies", 0, 500);
    let mut t = start(m);
    let r = t.ok("ticket.list", json!({}));
    assert_eq!(r["tickets"].as_array().unwrap().len(), 2);
    assert!(
        r["diagnostics"][0].as_str().unwrap().contains("github #2"),
        "{r}"
    );
    assert_eq!(
        t.err("ticket.get", json!({"id": "#2"})).0,
        ERR_UPSTREAM_ERROR
    );

    for (status, code) in [
        (401, ERR_AUTH_OR_PERMISSION),
        (403, ERR_AUTH_OR_PERMISSION),
        (429, ERR_RATE_LIMITED),
    ] {
        let mut m = build();
        m.force_with_headers(
            "GET",
            "/issues/2/dependencies",
            0,
            status,
            if status == 429 {
                vec![("retry-after".into(), "9".into())]
            } else {
                Vec::new()
            },
        );
        let mut t = start(m);
        let (c, _, data) = t.err("ticket.list", json!({}));
        assert_eq!(c, code, "{status}");
        if status == 429 {
            assert_eq!(data["retry_after_seconds"], 9);
        }
    }
}

#[test]
fn b6_b7_add_blocker_and_idempotency() {
    let mut m = MockRepo::new();
    m.add_open("blocker", &[]);
    m.add_open("target", &["autobuild:ready"]);
    let mut t = start(m);
    let r = t.ok(
        "ticket.add_blocker",
        json!({"id": "#2", "blocker_id": "#1"}),
    );
    assert_eq!(r["ticket"]["blocked_by"], json!(["#1"]));
    assert_eq!(r["ticket"]["blockers_resolved"], false);
    assert_eq!(r["ticket"]["status"], "ready");
    let posts = t.m().requests("POST", "/issues/2/dependencies/blocked_by");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].body, Some(json!({"issue_id": 1001})));

    // Existing edge: no POST.
    t.ok(
        "ticket.add_blocker",
        json!({"id": "2", "blocker_id": "gh#1"}),
    );
    assert_eq!(
        t.m()
            .requests("POST", "/issues/2/dependencies/blocked_by")
            .len(),
        1
    );

    // A racing creator: 422, but the read-back finds the edge.
    let mut m = MockRepo::new();
    m.add_open("blocker", &[]);
    m.add_open("target", &[]);
    m.dependency_post_race = true;
    let mut t = start(m);
    let r = t.ok(
        "ticket.add_blocker",
        json!({"id": "#2", "blocker_id": "#1"}),
    );
    assert_eq!(r["ticket"]["blocked_by"], json!(["#1"]));

    // A real refusal: 422 and no edge.
    let mut m = MockRepo::new();
    m.add_open("blocker", &[]);
    m.add_open("target", &[]);
    m.force("POST", "/dependencies/blocked_by", 1, 422);
    let mut t = start(m);
    let (code, msg, _) = t.err(
        "ticket.add_blocker",
        json!({"id": "#2", "blocker_id": "#1"}),
    );
    assert_eq!(code, ERR_INVALID_INPUT);
    assert!(msg.contains("GitHub refused blocker #1 for #2"), "{msg}");
}

#[test]
fn b8_b8a_add_blocker_refusals() {
    let mut m = MockRepo::new();
    m.add_open("one", &[]);
    m.add_pr("a pr");
    let mut t = start(m);
    for (p, needle) in [
        (
            json!({"id": "#1", "blocker_id": "#1"}),
            "cannot block itself",
        ),
        (
            json!({"id": "#1", "blocker_id": "1"}),
            "cannot block itself",
        ),
        (
            json!({"id": "#1", "blocker_id": "other/repo#7"}),
            "cross-repository blockers",
        ),
        (
            json!({"id": "#1", "blocker_id": "o/#7"}),
            "invalid issue reference",
        ),
        (
            json!({"id": "x", "blocker_id": "#2"}),
            "invalid GitHub ticket id",
        ),
    ] {
        t.refused("ticket.add_blocker", p, ERR_INVALID_INPUT, needle);
    }
    assert_eq!(t.requests(), 0, "pure refusals send nothing");
    t.refused(
        "ticket.add_blocker",
        json!({"id": "#1", "blocker_id": "#99"}),
        ERR_INVALID_INPUT,
        "unknown blocker #99",
    );
    t.refused(
        "ticket.add_blocker",
        json!({"id": "#1", "blocker_id": "#2"}),
        ERR_INVALID_INPUT,
        "unknown blocker #2",
    );
    t.refused(
        "ticket.add_blocker",
        json!({"id": "#99", "blocker_id": "#1"}),
        ERR_NOT_FOUND,
        "not found",
    );
    t.refused(
        "ticket.add_blocker",
        json!({"id": "#2", "blocker_id": "#1"}),
        ERR_NOT_FOUND,
        "pull request",
    );
    let before = t.requests();
    t.refused(
        "ticket.create",
        json!({"title": "x", "status": "ready", "blocked_by": ["other/repo#7"]}),
        ERR_INVALID_INPUT,
        "cross-repository blockers",
    );
    t.refused(
        "ticket.create",
        json!({"title": "x", "status": "ready", "parent_id": "other/repo#7"}),
        ERR_INVALID_INPUT,
        "cross-repository parents",
    );
    assert_eq!(t.requests(), before);
}

#[test]
fn b8b_b8c_b8e_validation_before_any_write() {
    // Stale reopened target + unknown blocker: no heal PATCH.
    let mut m = MockRepo::new();
    let n = stale(&mut m, &[]);
    let mut t = start(m);
    t.refused(
        "ticket.add_blocker",
        json!({"id": format!("#{n}"), "blocker_id": "#99"}),
        ERR_INVALID_INPUT,
        "unknown blocker",
    );
    assert_eq!(labels(&t, n), s(&["bug", "autobuild:ready"]));

    // Stale target + dependency list failure (500 and 403): no writes.
    for (status, code) in [(500, ERR_UPSTREAM_ERROR), (403, ERR_AUTH_OR_PERMISSION)] {
        let mut m = MockRepo::new();
        m.add_open("blocker", &[]);
        let n = stale(&mut m, &[]);
        m.force("GET", "/dependencies/blocked_by", 0, status);
        let mut t = start(m);
        for method in ["ticket.add_blocker", "ticket.remove_blocker"] {
            let (c, _, _) = t.err(method, json!({"id": format!("#{n}"), "blocker_id": "#1"}));
            assert_eq!(c, code, "{method} {status}");
        }
        assert_eq!(t.writes(), 0, "{status}");
    }

    // Clarification 4: an unidentified edge fails closed before the heal.
    let mut m = MockRepo::new();
    let anon = m.add_open("anon", &[]);
    m.issue_mut(anon).omit_all_repo_urls = true;
    m.add_open("blocker", &[]);
    let n = stale(&mut m, &[]);
    m.add_blocker_edge(n, local(anon));
    let mut t = start(m);
    t.refused(
        "ticket.add_blocker",
        json!({"id": format!("#{n}"), "blocker_id": "#2"}),
        ERR_UPSTREAM_ERROR,
        "blocker without a repository reference",
    );

    // Conflicting labels: refused before any write.
    let mut m = MockRepo::new();
    m.add_open("blocker", &[]);
    m.add_open("conflict", &["autobuild:ready", "autobuild:icebox"]);
    let mut t = start(m);
    for method in ["ticket.add_blocker", "ticket.remove_blocker"] {
        t.refused(
            method,
            json!({"id": "#2", "blocker_id": "#1"}),
            ERR_INVALID_INPUT,
            "multiple autobuild state labels",
        );
    }
}

#[test]
fn b8d_stale_target_heals_then_writes_the_edge() {
    let mut m = MockRepo::new();
    m.add_open("blocker", &[]);
    let n = stale(&mut m, &["priority:high"]);
    let mut t = start(m);
    let r = t.ok(
        "ticket.add_blocker",
        json!({"id": format!("#{n}"), "blocker_id": "#1"}),
    );
    assert_eq!(r["ticket"]["status"], "triage");
    assert_eq!(r["ticket"]["blocked_by"], json!(["#1"]));
    assert_eq!(r["ticket"]["priority"], "high");
    let log = t.log();
    let heal = position(&log, &format!("PATCH /issues/{n}"));
    let post = position(&log, &format!("POST /issues/{n}/dependencies/blocked_by"));
    let reget = log
        .iter()
        .rposition(|l| *l == format!("GET /issues/{n}"))
        .unwrap();
    assert!(heal < post && post < reget, "{log:#?}");
    assert_eq!(labels(&t, n), s(&["bug", "priority:high"]));
}

#[test]
fn stale_target_noop_edges_still_heal() {
    // Already-present add.
    let mut m = MockRepo::new();
    m.add_open("blocker", &[]);
    let n = stale(&mut m, &[]);
    m.add_blocker_edge(n, local(1));
    let mut t = start(m);
    let r = t.ok(
        "ticket.add_blocker",
        json!({"id": format!("#{n}"), "blocker_id": "#1"}),
    );
    assert_eq!(r["ticket"]["status"], "triage");
    assert_eq!(r["ticket"]["blocked_by"], json!(["#1"]));
    assert!(t.m().requests("POST", "/dependencies").is_empty());
    assert_eq!(t.m().requests("PATCH", &format!("/issues/{n}")).len(), 1);
    assert_eq!(labels(&t, n), s(&["bug"]));

    // Absent remove.
    let mut m = MockRepo::new();
    let n = stale(&mut m, &[]);
    let mut t = start(m);
    let r = t.ok(
        "ticket.remove_blocker",
        json!({"id": format!("#{n}"), "blocker_id": "#5"}),
    );
    assert_eq!(r["ticket"]["status"], "triage");
    assert!(t.m().requests("DELETE", "/").is_empty());
    assert_eq!(labels(&t, n), s(&["bug"]));
}

#[test]
fn b9_remove_blocker() {
    let mut m = MockRepo::new();
    m.add_open("blocker", &[]);
    m.add_open("target", &[]);
    m.add_blocker_edge(2, local(1));
    let mut t = start(m);
    let r = t.ok(
        "ticket.remove_blocker",
        json!({"id": "#2", "blocker_id": "#1"}),
    );
    assert_eq!(r["ticket"]["blocked_by"], json!([]));
    assert_eq!(r["ticket"]["blockers_resolved"], true);
    assert!(
        t.m()
            .logged("DELETE /issues/2/dependencies/blocked_by/1001")
    );
    // B9d: a local remove never GETs the blocker.
    assert!(!t.m().logged("GET /issues/1"), "{:#?}", t.log());

    // Absent edge: no DELETE.
    let before = t.writes();
    t.ok(
        "ticket.remove_blocker",
        json!({"id": "#2", "blocker_id": "#1"}),
    );
    assert_eq!(t.writes(), before);

    // DELETE 404 counts as success.
    let mut m = MockRepo::new();
    m.add_open("blocker", &[]);
    m.add_open("target", &[]);
    m.add_blocker_edge(2, local(1));
    m.force("DELETE", "/dependencies/blocked_by", 1, 404);
    let mut t = start(m);
    t.ok(
        "ticket.remove_blocker",
        json!({"id": "#2", "blocker_id": "#1"}),
    );
}

#[test]
fn b9a_b9b_b9c_foreign_removal_never_aliases_local_numbers() {
    let build = |with_foreign_edge: bool| {
        let mut m = MockRepo::new();
        for i in 1..=7 {
            m.add_open(&format!("local {i}"), &[]);
        }
        let target = m.add_open("target", &[]);
        let f = m.add_foreign("other/repo", 7, "foreign", "open", None);
        m.add_blocker_edge(target, local(7));
        if with_foreign_edge {
            m.add_blocker_edge(target, f);
        }
        m
    };
    let mut t = start(build(true));
    let foreign_id = t.m().get(&foreign("other/repo", 7)).unwrap().id;
    let r = t.ok(
        "ticket.remove_blocker",
        json!({"id": "#8", "blocker_id": "Other/Repo#7"}),
    );
    assert_eq!(r["ticket"]["blocked_by"], json!(["#7"]));
    assert!(t.m().logged(&format!(
        "DELETE /issues/8/dependencies/blocked_by/{foreign_id}"
    )));
    assert!(!t.m().logged("GET /issues/7"), "{:#?}", t.log());
    assert_eq!(t.m().issue(8).blocked_by, vec![local(7)]);

    // No matching foreign edge: zero writes, the local #7 edge untouched.
    let mut t = start(build(false));
    let r = t.ok(
        "ticket.remove_blocker",
        json!({"id": "#8", "blocker_id": "other/repo#7"}),
    );
    assert_eq!(r["ticket"]["blocked_by"], json!(["#7"]));
    assert_eq!(t.writes(), 0);
    assert_eq!(t.m().issue(8).blocked_by, vec![local(7)]);

    // A foreign DELETE 404 is success.
    let mut m = build(true);
    m.force("DELETE", "/dependencies/blocked_by", 1, 404);
    let mut t = start(m);
    t.ok(
        "ticket.remove_blocker",
        json!({"id": "#8", "blocker_id": "other/repo#7"}),
    );
}

#[test]
fn remove_self_check_compares_full_refs() {
    let mut m = MockRepo::new();
    for i in 1..=7 {
        m.add_open(&format!("local {i}"), &[]);
    }
    let f = m.add_foreign("other/repo", 7, "foreign", "open", None);
    m.add_blocker_edge(7, f);
    let mut t = start(m);
    let r = t.ok(
        "ticket.remove_blocker",
        json!({"id": "#7", "blocker_id": "other/repo#7"}),
    );
    assert_eq!(r["ticket"]["blocked_by"], json!([]));
    t.refused(
        "ticket.remove_blocker",
        json!({"id": "#7", "blocker_id": "octo/widgets#7"}),
        ERR_INVALID_INPUT,
        "cannot block itself",
    );
}

#[test]
fn b10_staged_ready_create() {
    let mut m = MockRepo::new();
    m.add_open("one", &[]);
    m.add_open("two", &[]);
    let mut t = start(m);
    t.clear_log();
    let tk =
        t.create(json!({"status": "ready", "blocked_by": ["#1", "2", "#1"], "labels": ["bug"]}));
    assert_eq!(tk["id"], "#3");
    assert_eq!(tk["status"], "ready");
    assert_eq!(tk["blocked_by"], json!(["#1", "#2"]));
    assert_eq!(tk["blockers_resolved"], false);
    let log = t.log();
    let post = position(&log, "POST /issues");
    let d1 = position(&log, "POST /issues/3/dependencies/blocked_by");
    let patch = position(&log, "PATCH /issues/3");
    let reget = log.iter().rposition(|l| l == "GET /issues/3").unwrap();
    assert!(post < d1 && d1 < patch && patch < reget, "{log:#?}");
    let m = t.m();
    let created = &m.requests("POST", "/repos/octo/widgets/issues")[0];
    assert_eq!(created.body.as_ref().unwrap()["labels"], json!(["bug"]));
    let patches = m.requests("PATCH", "/issues/3");
    assert_eq!(patches.len(), 1);
    assert_eq!(
        patches[0].body,
        Some(json!({"labels": ["bug", "autobuild:ready"]}))
    );
    assert_eq!(m.requests("POST", "/dependencies/blocked_by").len(), 2);
}

#[test]
fn b11_staged_create_failure_never_applies_ready() {
    let mut m = MockRepo::new();
    m.add_open("one", &[]);
    m.add_open("two", &[]);
    m.force("POST", "/dependencies/blocked_by", 2, 500);
    let mut t = start(m);
    let (code, msg, _) = t.create_err(json!({"status": "ready", "blocked_by": ["#1", "#2"]}));
    assert_eq!(code, ERR_UPSTREAM_ERROR);
    assert!(
        msg.contains("#3 (https://github.com/octo/widgets/issues/3) was created and left in triage, but attaching blocker #2 failed"),
        "{msg}"
    );
    assert!(t.m().requests("PATCH", "/issues/3").is_empty());
    assert!(labels(&t, 3).is_empty());
}

#[test]
fn b12_create_blocker_validation_and_unstaged_create() {
    let mut m = MockRepo::new();
    m.add_open("one", &[]);
    let mut t = start(m);
    t.refused(
        "ticket.create",
        json!({"title": "x", "status": "ready", "blocked_by": ["#1", "#99"]}),
        ERR_INVALID_INPUT,
        "unknown blocker #99",
    );
    let tk = t.create(json!({"status": "icebox", "blocked_by": ["#1"]}));
    assert_eq!(tk["status"], "icebox");
    assert_eq!(tk["blocked_by"], json!(["#1"]));
    let m = t.m();
    let created = &m.requests("POST", "/repos/octo/widgets/issues")[0];
    assert_eq!(
        created.body.as_ref().unwrap()["labels"],
        json!(["autobuild:icebox"])
    );
    assert!(m.requests("PATCH", "/issues/2").is_empty());
}

#[test]
fn b13_title_only_update_returns_hydrated_blockers() {
    let mut m = MockRepo::new();
    m.add_open("blocker", &[]);
    let n = m.add_node("parent", &[]);
    m.add_open("blocked", &["autobuild:ready"]);
    m.add_blocker_edge(3, local(1));
    m.set_parent(3, n);
    let mut t = start(m);
    let tk = t.update(json!({"id": "#3", "title": "renamed"}));
    assert_eq!(tk["title"], "renamed");
    assert_eq!(tk["blocked_by"], json!(["#1"]));
    assert_eq!(tk["blockers_resolved"], false);
    assert_eq!(tk["parent_id"], "#2");
}

// ===================================================================
// Integration tree
// ===================================================================

#[test]
fn n1_n2_node_and_parent_reads() {
    let mut m = MockRepo::new();
    let node = m.add_node("node", &["bug"]);
    let standin = m.add_open("stand-in", &["Node"]);
    let grouping = m.add_open("grouping", &[]);
    let a = m.add_open("child of node", &[]);
    m.set_parent(a, node);
    let b = m.add_open("child of grouping", &[]);
    m.set_parent(b, grouping);
    let c = m.add_open("child of stand-in", &[]);
    m.set_parent(c, standin);
    let mut t = start(m);
    let tk = t.get("#1");
    assert_eq!(tk["kind"], "node");
    assert_eq!(tk["labels"], json!(["bug"]));
    let tk = t.get("#2");
    assert_eq!(tk["kind"], "work");
    assert_eq!(tk["labels"], json!(["Node"]));
    assert_eq!(t.get("#4")["parent_id"], "#1");
    assert_eq!(t.get("#5")["parent_id"], Value::Null);
    assert_eq!(t.get("#6")["parent_id"], Value::Null);
}

#[test]
fn n2a_n2b_foreign_parent_never_aliases_and_lists_use_the_cache() {
    let mut m = MockRepo::new();
    for i in 1..=4 {
        m.add_open(&format!("filler {i}"), &[]);
    }
    let five = m.add_node("local five", &[]);
    assert_eq!(five, 5);
    let fp = m.add_foreign("other/repo", 5, "foreign parent", "open", None);
    let child = m.add_open("child", &[]);
    m.set_parent_key(local(child), fp);
    let real = m.add_open("real child", &[]);
    m.set_parent(real, 5);
    let mut t = start(m);
    t.clear_log();
    assert_eq!(t.get("#6")["parent_id"], Value::Null);
    assert!(!t.m().logged("GET /issues/5"), "{:#?}", t.log());

    t.clear_log();
    let r = t.ok("ticket.list", json!({}));
    let parents: Vec<Value> = r["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["parent_id"].clone())
        .collect();
    assert_eq!(parents[5], Value::Null);
    assert_eq!(parents[6], json!("#5"));
    assert!(
        !t.log()
            .iter()
            .any(|l| l.starts_with("GET /issues/") && !l.contains("dependencies")),
        "parents come from the listing: {:#?}",
        t.log()
    );
}

#[test]
fn n3_create_node_creates_exact_label() {
    let mut t = start(MockRepo::new());
    let tk = t.create(json!({"kind": "node", "labels": ["node", "bug"]}));
    assert_eq!(tk["kind"], "node");
    assert_eq!(tk["labels"], json!(["bug"]));
    assert_eq!(labels(&t, 1), s(&["bug", "node"]));
    let posts = t.m().requests("POST", "/labels");
    let node = posts
        .iter()
        .find(|p| p.body.as_ref().unwrap()["name"] == "node")
        .expect("node label created");
    assert_eq!(
        node.body.as_ref().unwrap()["description"],
        "Autobuild integration node"
    );
    // Memoized: a second node create does not re-inspect.
    t.clear_log();
    t.create(json!({"kind": "node"}));
    assert!(!t.m().logged("GET /labels/node"));

    // A `Node` stand-in on the repository is refused with zero writes.
    let mut m = MockRepo::new();
    m.labels.push("Node".into());
    let mut t = start(m);
    t.refused(
        "ticket.create",
        json!({"title": "x", "status": "triage", "kind": "node", "priority": "high"}),
        ERR_INVALID_INPUT,
        "repository label `Node` stands in for `node`",
    );
}

#[test]
fn n3a_n3b_n3e_promotion_refusals_write_nothing() {
    // N3a / N3e: a `Node` stand-in (also on the issue itself).
    let mut m = MockRepo::new();
    m.add_open("x", &["Node"]);
    let mut t = start(m);
    t.refused(
        "ticket.update",
        json!({"id": "#1", "kind": "node", "priority": "high", "labels": ["fresh"]}),
        ERR_INVALID_INPUT,
        "stands in for `node`",
    );
    assert!(t.m().requests("POST", "/labels").is_empty());

    // N3b: promotion + a failing tree check creates no label.
    let mut m = MockRepo::new();
    m.add_open("x", &[]);
    m.add_open("not a node", &[]);
    let mut t = start(m);
    t.refused(
        "ticket.update",
        json!({"id": "#1", "kind": "node", "priority": "high", "parent_id": "#2"}),
        ERR_INVALID_INPUT,
        "parent #2 is not an integration node",
    );
    assert!(t.m().requests("POST", "/labels").is_empty());
}

#[test]
fn n3c_n3d_node_label_create_races() {
    // The race happens in the write phase: the label POST is the only write.
    let mut m = MockRepo::new();
    m.race_label = Some("Node".into());
    let mut t = start(m);
    let (code, msg, _) = t.create_err(json!({"kind": "node"}));
    assert_eq!(code, ERR_INVALID_INPUT);
    assert!(msg.contains("stands in for `node`"), "{msg}");
    let m = t.m();
    assert_eq!(m.writes().len(), 1, "only the node label POST");
    assert_eq!(m.requests("POST", "/labels").len(), 1);
    assert_eq!(
        m.requests("GET", "/labels/node").len(),
        2,
        "inspect, then re-read"
    );
    assert!(m.requests("POST", "/repos/octo/widgets/issues").is_empty());
    drop(m);

    let mut m = MockRepo::new();
    m.label_create_race = true;
    let mut t = start(m);
    let tk = t.create(json!({"kind": "node"}));
    assert_eq!(tk["kind"], "node");
}

#[test]
fn n4_create_with_parent() {
    let mut m = MockRepo::new();
    m.add_node("epic", &[]);
    m.add_open("plain", &[]);
    let mut t = start(m);
    t.clear_log();
    let tk = t.create(json!({"parent_id": "#1", "status": "ready"}));
    assert_eq!(tk["parent_id"], "#1");
    assert_eq!(tk["status"], "ready");
    let log = t.log();
    assert!(position(&log, "POST /issues") < position(&log, "POST /issues/1/sub_issues"));
    let sub = t.m().requests("POST", "/issues/1/sub_issues");
    assert_eq!(
        sub[0].body,
        Some(json!({"sub_issue_id": 1003, "replace_parent": true}))
    );
    for (parent, needle) in [
        ("#2", "not an integration node"),
        ("#99", "parent #99 not found"),
    ] {
        t.refused(
            "ticket.create",
            json!({"title": "x", "status": "triage", "parent_id": parent}),
            ERR_INVALID_INPUT,
            needle,
        );
    }
}

#[test]
fn n5a_n5b_parent_move_and_noop() {
    let mut m = MockRepo::new();
    m.add_node("A", &[]);
    m.add_node("B", &[]);
    let n = m.add_open("child", &["autobuild:ready"]);
    m.set_parent(n, 1);
    let mut t = start(m);

    // N5b: same parent → no writes, no re-GET.
    t.clear_log();
    let tk = t.update(json!({"id": "#3", "parent_id": "#1"}));
    assert_eq!(tk["parent_id"], "#1");
    assert_eq!(t.writes(), 0);
    assert_eq!(t.log().iter().filter(|l| *l == "GET /issues/3").count(), 1);

    // N5a: parent-only move.
    t.clear_log();
    let tk = t.update(json!({"id": "#3", "parent_id": "#2"}));
    assert_eq!(tk["parent_id"], "#2");
    assert_eq!(tk["status"], "ready");
    let log = t.log();
    let post = position(&log, "POST /issues/2/sub_issues");
    let reget = log.iter().rposition(|l| l == "GET /issues/3").unwrap();
    assert!(post < reget, "{log:#?}");
    assert!(t.m().requests("PATCH", "/").is_empty());
    assert_eq!(t.m().issue(3).parent, Some(local(2)));
}

#[test]
fn n5c_sub_issue_422_read_back() {
    let mut m = MockRepo::new();
    m.add_node("A", &[]);
    m.add_open("child", &[]);
    m.sub_issue_post_race = true;
    let mut t = start(m);
    let tk = t.update(json!({"id": "#2", "parent_id": "#1"}));
    assert_eq!(tk["parent_id"], "#1");

    let mut m = MockRepo::new();
    m.add_node("A", &[]);
    m.add_open("child", &[]);
    m.force("POST", "/sub_issues", 1, 422);
    let mut t = start(m);
    let (code, msg, _) = t.err("ticket.update", json!({"id": "#2", "parent_id": "#1"}));
    assert_eq!(code, ERR_INVALID_INPUT);
    assert!(
        msg.contains("GitHub refused to make #2 a sub-issue of #1"),
        "{msg}"
    );
}

#[test]
fn n6_n6a_n6b_clear_parent() {
    let mut m = MockRepo::new();
    m.add_node("A", &[]);
    m.add_open("child", &[]);
    m.set_parent(2, 1);
    let mut t = start(m);
    t.clear_log();
    let tk = t.update(json!({"id": "#2", "parent_id": null}));
    assert_eq!(tk["parent_id"], Value::Null);
    let del = t.m().requests("DELETE", "/issues/1/sub_issue");
    assert_eq!(del.len(), 1);
    assert_eq!(del[0].body, Some(json!({"sub_issue_id": 1002})));
    let log = t.log();
    assert!(
        position(&log, "DELETE /issues/1/sub_issue")
            < log.iter().rposition(|l| l == "GET /issues/2").unwrap()
    );
    assert_eq!(t.m().issue(2).parent, None);

    // DELETE 404 → success.
    let mut m = MockRepo::new();
    m.add_node("A", &[]);
    m.add_open("child", &[]);
    m.set_parent(2, 1);
    m.force("DELETE", "/sub_issue", 1, 404);
    let mut t = start(m);
    t.update(json!({"id": "#2", "parent_id": null}));

    // Grouping or foreign parents: nothing to clear.
    let mut m = MockRepo::new();
    m.add_open("grouping", &[]);
    m.add_open("child", &[]);
    m.set_parent(2, 1);
    let fp = m.add_foreign("other/repo", 5, "foreign", "open", None);
    m.add_open("foreign child", &[]);
    m.set_parent_key(local(3), fp);
    let mut t = start(m);
    t.update(json!({"id": "#2", "parent_id": null}));
    t.update(json!({"id": "#3", "parent_id": null}));
    assert_eq!(t.writes(), 0);
    assert!(!t.m().logged("GET /issues/5"));
}

#[test]
fn n7_n7a_parent_refusals() {
    let mut m = MockRepo::new();
    m.add_node("A", &[]);
    m.add_node("B", &[]);
    m.set_parent(2, 1);
    m.add_open("grouping", &[]);
    m.add_open("grouped", &[]);
    m.set_parent(4, 3);
    for i in 5..=5 {
        m.add_node(&format!("node {i}"), &[]);
    }
    let fp = m.add_foreign("other/repo", 5, "foreign", "open", None);
    m.add_open("foreign child", &[]);
    m.set_parent_key(local(6), fp);
    let mut t = start(m);
    t.refused(
        "ticket.update",
        json!({"id": "#1", "parent_id": "#2"}),
        ERR_INVALID_INPUT,
        "cycle: #2 descends from #1",
    );
    t.refused(
        "ticket.update",
        json!({"id": "#4", "parent_id": "#1"}),
        ERR_INVALID_INPUT,
        "remove it from #3 first",
    );
    t.clear_log();
    t.refused(
        "ticket.update",
        json!({"id": "#6", "parent_id": "#1"}),
        ERR_INVALID_INPUT,
        "#6 is a sub-issue of other/repo#5; remove it there first",
    );
    assert!(!t.m().logged("GET /issues/5"), "{:#?}", t.log());
}

#[test]
fn n7b_ancestor_walk_bounds() {
    // An 11-deep local chain.
    let mut m = MockRepo::new();
    for i in 1..=12 {
        m.add_node(&format!("n{i}"), &[]);
    }
    for k in 1..=11 {
        m.set_parent(k, k + 1);
    }
    m.add_open("child", &[]);
    let mut t = start(m);
    t.refused(
        "ticket.update",
        json!({"id": "#13", "parent_id": "#1"}),
        ERR_INVALID_INPUT,
        "deeper than 10",
    );

    // A pre-existing loop C↔D terminates.
    let mut m = MockRepo::new();
    m.add_node("C", &[]);
    m.add_node("D", &[]);
    m.set_parent(1, 2);
    m.set_parent(2, 1);
    m.add_open("child", &[]);
    let mut t = start(m);
    t.refused(
        "ticket.update",
        json!({"id": "#3", "parent_id": "#1"}),
        ERR_INVALID_INPUT,
        "existing parent cycle at #1",
    );

    // A foreign ancestor stops the walk.
    let mut m = MockRepo::new();
    m.add_node("A", &[]);
    let fp = m.add_foreign("other/repo", 9, "foreign", "open", None);
    m.set_parent_key(local(1), fp);
    m.add_open("child", &[]);
    let mut t = start(m);
    assert_eq!(
        t.update(json!({"id": "#2", "parent_id": "#1"}))["parent_id"],
        "#1"
    );
}

#[test]
fn n8_demotion() {
    // N8a: only a foreign child.
    let mut m = MockRepo::new();
    m.add_node("node", &[]);
    let f = m.add_foreign("other/repo", 9, "foreign child", "open", None);
    m.set_parent_key(f, local(1));
    let mut t = start(m);
    t.refused(
        "ticket.update",
        json!({"id": "#1", "kind": "work"}),
        ERR_INVALID_INPUT,
        "it still has 1 sub-issue(s) (other/repo#9)",
    );

    // N8b: a PR child.
    let mut m = MockRepo::new();
    m.add_node("node", &[]);
    let pr = m.add_pr("pr");
    m.set_parent(pr, 1);
    let mut t = start(m);
    t.refused(
        "ticket.update",
        json!({"id": "#1", "kind": "work"}),
        ERR_INVALID_INPUT,
        "(#2)",
    );

    // N8c: a lagging positive summary with an empty page.
    let mut m = MockRepo::new();
    m.add_node("node", &[]);
    m.issue_mut(1).sub_total_override = Some(2);
    let mut t = start(m);
    t.refused(
        "ticket.update",
        json!({"id": "#1", "kind": "work"}),
        ERR_INVALID_INPUT,
        "still has 2 sub-issue(s)",
    );

    // N8d: no children → demotes, visible and priority labels kept.
    let mut m = MockRepo::new();
    m.add_node("node", &["bug", "priority:high"]);
    let mut t = start(m);
    let tk = t.update(json!({"id": "#1", "kind": "work"}));
    assert_eq!(tk["kind"], "work");
    assert_eq!(tk["labels"], json!(["bug"]));
    assert_eq!(labels(&t, 1), s(&["bug", "priority:high"]));

    // N8e: 101 children → one sub-issues request.
    let mut m = MockRepo::new();
    m.add_node("node", &[]);
    for i in 0..101 {
        let c = m.add_open(&format!("c{i}"), &[]);
        m.set_parent(c, 1);
    }
    let mut t = start(m);
    t.refused(
        "ticket.update",
        json!({"id": "#1", "kind": "work"}),
        ERR_INVALID_INPUT,
        "(#2, #3, #4, …)",
    );
    assert_eq!(t.m().requests("GET", "/issues/1/sub_issues").len(), 1);
}

#[test]
fn n10_combined_update() {
    let mut m = MockRepo::new();
    m.add_open("x", &["bug", "priority:low"]);
    m.assignable.push("bob".into());
    let mut t = start(m);
    let tk = t.update(json!({
        "id": "#1", "status": "ready", "priority": "urgent", "kind": "node",
        "labels": ["docs", "NODE"], "assignees": ["bob", "me"],
    }));
    assert_eq!(tk["status"], "ready");
    assert_eq!(tk["priority"], "urgent");
    assert_eq!(tk["kind"], "node");
    assert_eq!(tk["labels"], json!(["docs"]));
    assert_eq!(tk["assignees"], json!(["bob", "octocat"]));
    let p = t.m().requests("PATCH", "/issues/1");
    assert_eq!(p.len(), 1);
    assert_eq!(
        p[0].body,
        Some(json!({
            "labels": ["docs", "priority:urgent", "node", "autobuild:ready"],
            "assignees": ["bob", "octocat"],
        }))
    );
}

#[test]
fn u1_stale_target_refusals_write_nothing() {
    let mut m = MockRepo::new();
    m.add_node("node", &[]);
    m.add_open("plain", &[]);
    let n = stale(&mut m, &[]);
    let mut t = start(m);
    for (p, needle) in [
        (
            json!({"id": format!("#{n}"), "title": "x", "parent_id": "#2"}),
            "not an integration node",
        ),
        (
            json!({"id": format!("#{n}"), "title": "x", "assignees": ["ghost"]}),
            "cannot be assigned",
        ),
        (
            json!({"id": format!("#{n}"), "parent_id": "#99"}),
            "not found",
        ),
    ] {
        t.refused("ticket.update", p, ERR_INVALID_INPUT, needle);
    }
    // A stale node with a child refuses demotion without healing.
    let mut m = MockRepo::new();
    let n = stale(&mut m, &["node"]);
    let c = m.add_open("child", &[]);
    m.set_parent(c, n);
    let mut t = start(m);
    t.refused(
        "ticket.update",
        json!({"id": "#1", "kind": "work"}),
        ERR_INVALID_INPUT,
        "still has 1 sub-issue(s)",
    );
    assert_eq!(labels(&t, 1), s(&["bug", "autobuild:ready", "node"]));
}

#[test]
fn explicit_status_repair_is_kept() {
    let mut m = MockRepo::new();
    m.add_open(
        "conflict",
        &["bug", "autobuild:ready", "autobuild:in-progress"],
    );
    m.add_issue_with(
        "undecidable",
        "open",
        Some("reopened"),
        &["bug", "autobuild:ready"],
        vec![],
    );
    let mut t = start(m);
    assert_eq!(
        t.update(json!({"id": "#1", "status": "ready", "priority": "high"}))["status"],
        "ready"
    );
    assert_eq!(
        labels(&t, 1),
        s(&["bug", "priority:high", "autobuild:ready"])
    );
    assert_eq!(
        t.update(json!({"id": "#2", "status": "ready"}))["status"],
        "ready"
    );
    assert!(t.m().requests("POST", "/graphql").is_empty());
}

#[test]
fn w1_w2_parent_write_then_patch_failures() {
    // W1: parent set, PATCH 500 → -32006 with context; parent stays set.
    let mut m = MockRepo::new();
    m.add_node("A", &[]);
    m.add_open("child", &[]);
    m.force("PATCH", "/issues/2", 1, 500);
    let mut t = start(m);
    let (code, msg, _) = t.err(
        "ticket.update",
        json!({"id": "#2", "parent_id": "#1", "title": "renamed"}),
    );
    assert_eq!(code, ERR_UPSTREAM_ERROR);
    assert!(
        msg.contains("#2 parent set to #1 but update failed"),
        "{msg}"
    );
    assert_eq!(t.m().issue(2).parent, Some(local(1)));

    // W1b: a 429 keeps -32005 and its data.
    let mut m = MockRepo::new();
    m.add_node("A", &[]);
    m.add_open("child", &[]);
    m.force_with_headers(
        "PATCH",
        "/issues/2",
        1,
        429,
        vec![("retry-after".into(), "17".into())],
    );
    let mut t = start(m);
    let (code, msg, data) = t.err(
        "ticket.update",
        json!({"id": "#2", "parent_id": "#1", "title": "renamed"}),
    );
    assert_eq!(code, ERR_RATE_LIMITED);
    assert_eq!(data["retry_after_seconds"], 17);
    assert!(msg.contains("parent set to #1 but update failed"), "{msg}");

    // W2: the parent write fails → no PATCH.
    let mut m = MockRepo::new();
    m.add_node("A", &[]);
    m.add_open("child", &[]);
    m.force("POST", "/sub_issues", 1, 500);
    let mut t = start(m);
    let (code, _, _) = t.err(
        "ticket.update",
        json!({"id": "#2", "parent_id": "#1", "title": "renamed"}),
    );
    assert_eq!(code, ERR_UPSTREAM_ERROR);
    assert!(t.m().requests("PATCH", "/").is_empty());
}
