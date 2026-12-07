//! `[tickets].scope_label` (tickets.md §1, Tracker Scope; §5.2 "Scope
//! filter"; §5.3 "Scope during writes"): in-process server and watch tests
//! over the stateful mock.

mod support;

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ab_github::EnvSource;
use ab_github::testing::{FakeCommandRunner, ManualClock};
use ab_ticket_protocol::{
    ERR_AUTH_OR_PERMISSION, ERR_INVALID_INPUT, ERR_NOT_FOUND, InitializeParams,
};
use ab_tickets_github::ops::Ctx;
use ab_tickets_github::watch::{Emit, WatchEngine};
use ab_tickets_github::{Deps, Session};
use serde_json::{Value, json};
use support::mock_github::{Ev, MockRepo, Shared, fake_transport, local, lock, shared};

const SCOPE: &str = "ab-managed";
const REPO: &str = "/repos/octo/widgets";

/// The `AbIssueList` reply of a server whose schema lacks a selected field:
/// `ticket.list` falls back to the REST listing.
fn schema_unsupported() -> Value {
    json!({"errors": [{"extensions": {"code": "undefinedField"}, "message": "Field 'blockedBy' doesn't exist on type 'Issue'"}]})
}

fn issue_path(n: u64) -> String {
    format!("{REPO}/issues/{n}")
}

fn env() -> Arc<dyn EnvSource> {
    let env: HashMap<String, String> =
        HashMap::from([("GITHUB_TOKEN".to_string(), "test-token".to_string())]);
    Arc::new(env)
}

fn runner() -> Arc<FakeCommandRunner> {
    let runner = Arc::new(FakeCommandRunner::new());
    runner.push_error(io::ErrorKind::NotFound, "no gh");
    runner
}

fn with_adapter(config: Value) -> Value {
    let mut config = config;
    if config.get("adapter").is_none() {
        config["adapter"] = json!({"repo": "octo/widgets"});
    }
    config
}

fn scoped() -> Value {
    json!({ "scope_label": SCOPE })
}

/// An in-process adapter session over the shared mock.
struct T {
    session: Session,
    mock: Shared,
    next_id: i64,
}

fn harness(mock: MockRepo, config: Value) -> T {
    harness_shared(shared(mock), config)
}

fn harness_shared(mock: Shared, config: Value) -> T {
    let deps = Deps {
        env: env(),
        runner: runner(),
        clock: Arc::new(ManualClock::at_epoch_secs(1_700_000_000)),
        transport: fake_transport(mock.clone()),
        on_fatal: Arc::new(|_| {}),
    };
    let mut t = T {
        session: Session::new(deps),
        mock,
        next_id: 1,
    };
    t.ok(
        "initialize",
        json!({
            "protocol_version": 1,
            "repo_root": "/nonexistent/repo",
            "base_branch": "main",
            "config": with_adapter(config),
        }),
    );
    t
}

impl T {
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let resp: Value = serde_json::from_str(
            &self
                .session
                .handle_line(line.to_string().as_bytes())
                .expect("a response"),
        )
        .unwrap();
        assert_eq!(resp["id"], json!(id));
        resp
    }

    #[track_caller]
    fn ok(&mut self, method: &str, params: Value) -> Value {
        let resp = self.call(method, params);
        assert!(resp.get("error").is_none(), "{method}: {resp}");
        resp["result"].clone()
    }

    /// The error `(code, message)`; asserts no `result` (so no ticket).
    #[track_caller]
    fn err(&mut self, method: &str, params: Value) -> (i64, String) {
        let resp = self.call(method, params);
        assert!(resp.get("result").is_none(), "{method}: {resp}");
        let e = resp
            .get("error")
            .unwrap_or_else(|| panic!("{method}: {resp}"));
        (
            e["code"].as_i64().unwrap(),
            e["message"].as_str().unwrap().to_string(),
        )
    }

    fn mock(&self) -> std::sync::MutexGuard<'_, MockRepo> {
        lock(&self.mock)
    }

    /// `METHOD path` of every request logged so far (repo prefix stripped).
    fn log(&self) -> Vec<String> {
        self.mock().request_log()
    }

    fn labels(&self, n: u64) -> Vec<String> {
        self.mock().issue(n).labels.clone()
    }

    fn has_scope(&self, n: u64) -> bool {
        self.labels(n).iter().any(|l| l.eq_ignore_ascii_case(SCOPE))
    }
}

/// The requests logged after the first one equal to `entry`.
#[track_caller]
fn after(log: &[String], entry: &str) -> Vec<String> {
    let at = log
        .iter()
        .position(|l| l == entry)
        .unwrap_or_else(|| panic!("`{entry}` not in {log:#?}"));
    log[at + 1..].to_vec()
}

fn ids(list: &Value) -> Vec<String> {
    list["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_string())
        .collect()
}

/// Strips the scope label from issue `n` right before the `nth` (1-based)
/// request matching `method` and exact `path` is handled.
fn strip_scope_before(mock: &Shared, method: &'static str, path: String, nth: usize, n: u64) {
    let inner = mock.clone();
    let hits = AtomicUsize::new(0);
    lock(mock).add_hook(move |m, p| {
        if m == method && p == path && hits.fetch_add(1, Ordering::SeqCst) + 1 == nth {
            lock(&inner)
                .issue_mut(n)
                .labels
                .retain(|l| !l.eq_ignore_ascii_case(SCOPE));
        }
    });
}

/// Forces the `nth` PATCH of issue `n` to answer 200 with `n`'s current
/// representation carrying `labels` (the PATCH itself is not applied).
fn force_patch_labels(mock: &mut MockRepo, n: u64, nth: usize, labels: &[&str]) {
    let body = mock.issue_value_with_labels(n, labels);
    mock.force_reply("PATCH", &issue_path(n), nth, 200, Vec::new(), body);
    mock.forced.last_mut().unwrap().exact = true;
}

fn stale(mock: &mut MockRepo, title: &str, labels: &[&str]) -> u64 {
    let mut tl: Vec<Ev> = labels.iter().map(|l| Ev::Labeled(l.to_string())).collect();
    tl.push(Ev::Reopened);
    mock.add_issue_with(title, "open", Some("reopened"), labels, tl)
}

// --- S1 list ---------------------------------------------------------------

#[test]
fn s1_list_filters_server_side_and_hides_the_scope_label() {
    for ignore_filter in [false, true] {
        let mut mock = MockRepo::new();
        mock.add_open("in", &[SCOPE, "bug"]); // #1
        mock.add_open("out", &["bug"]); // #2
        mock.add_open("in, upper", &["AB-MANAGED", "autobuild:ready"]); // #3
        mock.add_closed("out closed", Some("completed"), &["bug"]); // #4
        mock.ignore_label_filter = ignore_filter;
        let mut t = harness(mock, scoped());

        let list = t.ok("ticket.list", json!({"include_closed": true}));
        assert_eq!(ids(&list), vec!["#1", "#3"], "{list}");
        assert_eq!(list["tickets"][0]["labels"], json!(["bug"]));
        assert_eq!(list["tickets"][1]["labels"], json!([]));
        assert_eq!(list["tickets"][1]["status"], "ready");
        assert_eq!(list["diagnostics"], json!([]), "skipped silently");

        // `include_closed` filters server-side on the GraphQL issue listing.
        let vars = t.mock().issue_list_variables();
        assert_eq!(vars.len(), 1, "{vars:?}");
        assert_eq!(vars[0]["labels"], json!(["ab-managed"]), "{vars:?}");
        assert!(
            t.mock()
                .requests("GET", &format!("{REPO}/issues"))
                .iter()
                .all(|l| l.path != format!("{REPO}/issues")),
            "no REST listing"
        );

        // The open listing filters server-side on the same GraphQL listing.
        let open = t.ok("ticket.list", json!({}));
        assert_eq!(ids(&open), vec!["#1", "#3"], "{open}");
        let vars = t.mock().issue_list_variables();
        assert_eq!(vars.len(), 2, "{vars:?}");
        assert_eq!(vars[1]["labels"], json!(["ab-managed"]), "{vars:?}");
        assert_eq!(vars[1]["states"], json!(["OPEN"]), "{vars:?}");

        // The REST fallback filters server-side on `labels=`.
        t.mock().queue_issue_list_reply(200, schema_unsupported());
        let open = t.ok("ticket.list", json!({}));
        assert_eq!(ids(&open), vec!["#1", "#3"], "{open}");
        let lists = t.mock().requests("GET", &format!("{REPO}/issues"));
        let listing = lists.iter().find(|l| l.path == format!("{REPO}/issues"));
        assert!(
            listing
                .unwrap()
                .query
                .split('&')
                .any(|kv| kv == "labels=ab-managed"),
            "{lists:?}"
        );
        assert!(t.mock().writes().is_empty());
    }
}

#[test]
fn s1_scope_label_with_space_and_non_ascii_is_encoded_and_matched_case_insensitively() {
    let mut mock = MockRepo::new();
    mock.add_open("in", &["auto build ✓", "bug", "autobuild:ready"]); // #1
    mock.add_open("out", &["bug"]); // #2
    let mut t = harness(mock, json!({ "scope_label": "Auto Build ✓" }));
    let list = t.ok("ticket.list", json!({}));
    assert_eq!(ids(&list), vec!["#1"]);
    assert_eq!(list["tickets"][0]["labels"], json!(["bug"]));
    assert_eq!(
        t.mock().issue_list_variables()[0]["labels"],
        json!(["Auto Build ✓"]),
        "a GraphQL variable, sent verbatim"
    );
    // The REST fallback encodes it into the URL.
    t.mock().queue_issue_list_reply(200, schema_unsupported());
    assert_eq!(ids(&t.ok("ticket.list", json!({}))), vec!["#1"]);
    let listing = t.mock().requests("GET", &format!("{REPO}/issues"))[0].clone();
    assert!(
        listing.query.contains("labels=Auto%20Build%20%E2%9C%93"),
        "{}",
        listing.query
    );

    // A status change keeps the label in the issue's own spelling; an
    // explicit spelling of it in `labels` is dropped as redundant.
    t.ok(
        "ticket.update",
        json!({"id": "#1", "status": "in_progress", "labels": ["AUTO BUILD ✓", "x"]}),
    );
    let labels = t.labels(1);
    assert_eq!(
        labels
            .iter()
            .filter(|l| l.to_lowercase() == "auto build ✓")
            .count(),
        1,
        "{labels:?}"
    );
    assert!(labels.contains(&"auto build ✓".to_string()), "{labels:?}");
    assert!(labels.contains(&"autobuild:in-progress".to_string()));
    assert!(labels.contains(&"x".to_string()));
}

// --- S2 get ----------------------------------------------------------------

#[test]
fn s2_get_out_of_scope_is_not_found_without_timeline_or_heal() {
    let mut mock = MockRepo::new();
    mock.add_open("in", &[SCOPE]); // #1
    stale(&mut mock, "out, stale", &["autobuild:ready"]); // #2
    let mut t = harness(mock, scoped());
    let (code, msg) = t.err("ticket.get", json!({"id": "#2"}));
    assert_eq!(code, ERR_NOT_FOUND);
    assert!(
        msg.contains("#2 is outside this tracker's scope (missing label `ab-managed`)"),
        "{msg}"
    );
    assert_eq!(t.mock().timeline_graphql_calls(), 0);
    assert!(t.mock().writes().is_empty());

    let got = t.ok("ticket.get", json!({"id": "#1"}));
    assert_eq!(got["ticket"]["id"], "#1");
    assert_eq!(got["ticket"]["labels"], json!([]));
}

// --- S3 create -------------------------------------------------------------

#[test]
fn s3_create_applies_the_scope_label_and_creates_it_on_demand() {
    let mut t = harness(
        MockRepo::new(),
        json!({ "scope_label": SCOPE, "create_labels": ["autobuild"] }),
    );
    let r = t.ok(
        "ticket.create",
        json!({"title": "new", "body": "", "status": "triage", "labels": ["AB-Managed", "x"]}),
    );
    assert_eq!(r["ticket"]["labels"], json!(["x", "autobuild"]));
    let log = t.log();
    let label_post = log
        .iter()
        .position(|l| l == "POST /labels")
        .expect("label created");
    let issue_post = log.iter().position(|l| l == "POST /issues").unwrap();
    assert!(label_post < issue_post, "{log:#?}");
    let posts = t.mock().requests("POST", &format!("{REPO}/labels"));
    assert!(
        posts
            .iter()
            .any(|p| p.body.as_ref().unwrap()["name"] == SCOPE),
        "{posts:?}"
    );
    let sent = t.mock().requests("POST", &format!("{REPO}/issues"))[0]
        .body
        .clone()
        .unwrap();
    let sent: Vec<String> = serde_json::from_value(sent["labels"].clone()).unwrap();
    assert_eq!(
        sent.iter()
            .filter(|l| l.eq_ignore_ascii_case(SCOPE))
            .count(),
        1,
        "{sent:?}"
    );
    assert!(sent.contains(&"x".into()) && sent.contains(&"autobuild".into()));
    assert!(t.has_scope(1));
}

#[test]
fn s3_staged_ready_and_create_and_close_keep_the_scope_label() {
    let mut mock = MockRepo::new();
    let blocker = mock.add_open("blocker", &[SCOPE]); // #1
    let mut t = harness(mock, scoped());
    let r = t.ok(
        "ticket.create",
        json!({"title": "staged", "body": "", "status": "ready", "blocked_by": [format!("#{blocker}")]}),
    );
    assert_eq!(r["ticket"]["status"], "ready");
    assert!(t.has_scope(2));
    assert!(t.labels(2).contains(&"autobuild:ready".to_string()));

    let r = t.ok(
        "ticket.create",
        json!({"title": "done", "body": "", "status": "done"}),
    );
    assert_eq!(r["ticket"]["status"], "done");
    assert_eq!(t.mock().issue(3).state, "closed");
    assert!(t.has_scope(3));
}

// --- S4 update / close / heal keep the label -------------------------------

#[test]
fn s4_every_write_keeps_the_scope_label() {
    let mut mock = MockRepo::new();
    mock.add_open("a", &[SCOPE, "bug", "autobuild:ready"]); // #1
    let mut t = harness(mock, scoped());

    // Title-only edit sends no labels at all.
    t.ok("ticket.update", json!({"id": "#1", "title": "renamed"}));
    let patch = t.mock().requests("PATCH", &issue_path(1))[0].body.clone();
    assert!(patch.unwrap().get("labels").is_none());
    assert!(t.has_scope(1));

    for step in [
        json!({"id": "#1", "status": "in_progress"}),
        json!({"id": "#1", "labels": ["feature"]}),
        json!({"id": "#1", "status": "done"}),
        json!({"id": "#1", "status": "closed"}),
        json!({"id": "#1", "status": "done"}),
        json!({"id": "#1", "status": "ready"}),
    ] {
        let r = t.ok("ticket.update", step.clone());
        assert!(t.has_scope(1), "{step}: {:?}", t.labels(1));
        assert!(
            !r["ticket"]["labels"].to_string().contains(SCOPE),
            "hidden: {r}"
        );
    }
    let labels = t.labels(1);
    assert!(labels.contains(&"feature".to_string()), "{labels:?}");
    assert!(!labels.contains(&"bug".to_string()), "{labels:?}");
}

#[test]
fn s4_read_and_blocker_heals_keep_the_scope_label() {
    let mut mock = MockRepo::new();
    stale(&mut mock, "list heal", &[SCOPE, "autobuild:ready"]); // #1
    stale(&mut mock, "blocker heal", &[SCOPE, "x", "autobuild:ready"]); // #2
    mock.add_open("blocker", &[SCOPE]); // #3
    let mut t = harness(mock, scoped());

    let list = t.ok("ticket.list", json!({}));
    assert_eq!(list["tickets"][0]["status"], "triage", "{list}");
    assert_eq!(t.labels(1), vec![SCOPE.to_string()]);

    t.ok(
        "ticket.add_blocker",
        json!({"id": "#2", "blocker_id": "#3"}),
    );
    assert_eq!(t.labels(2), vec![SCOPE.to_string(), "x".to_string()]);
}

// --- S5 writes on an out-of-scope target ------------------------------------

#[test]
fn s5_writes_on_out_of_scope_targets_are_refused_before_any_write() {
    let mut mock = MockRepo::new();
    mock.add_open("in", &[SCOPE]); // #1
    stale(&mut mock, "out", &["autobuild:ready"]); // #2
    mock.add_blocker_edge(2, local(1));
    let mut t = harness(mock, scoped());
    for (method, params) in [
        ("ticket.update", json!({"id": "#2", "title": "x"})),
        ("ticket.update", json!({"id": "#2", "status": "done"})),
        (
            "ticket.add_blocker",
            json!({"id": "#2", "blocker_id": "#1"}),
        ),
        (
            "ticket.remove_blocker",
            json!({"id": "#2", "blocker_id": "#1"}),
        ),
    ] {
        let (code, msg) = t.err(method, params.clone());
        assert_eq!(code, ERR_NOT_FOUND, "{method} {params}");
        assert!(msg.contains("outside this tracker's scope"), "{msg}");
    }
    assert!(t.mock().writes().is_empty());
    assert_eq!(t.mock().timeline_graphql_calls(), 0, "no timeline check");
}

// --- S6 watch --------------------------------------------------------------

struct W {
    mock: Shared,
    ctx: Arc<Ctx>,
    engine: WatchEngine,
}

fn watch(mock: MockRepo, config: Value) -> W {
    let mock = shared(mock);
    let params: InitializeParams = serde_json::from_value(json!({
        "protocol_version": 1,
        "repo_root": "/nonexistent/repo",
        "base_branch": "main",
        "config": with_adapter(config),
    }))
    .unwrap();
    let ctx = Ctx::new(
        &params,
        env(),
        runner(),
        Arc::new(ManualClock::at_epoch_secs(1_700_000_000)),
        fake_transport(mock.clone()),
    );
    W {
        mock,
        ctx: Arc::new(ctx),
        engine: WatchEngine::new(),
    }
}

impl W {
    fn poll(&mut self) -> Vec<Emit> {
        let out = self.engine.poll_once(&self.ctx, &|| false);
        assert!(out.committed, "{out:?}");
        out.events
    }

    fn snapshot_ids(&mut self) -> Vec<String> {
        match self.poll().as_slice() {
            [Emit::Snapshot(s)] => s.tickets.iter().map(|t| t.id.clone()).collect(),
            other => panic!("expected one snapshot, got {other:#?}"),
        }
    }

    fn mock(&self) -> std::sync::MutexGuard<'_, MockRepo> {
        lock(&self.mock)
    }
}

fn removed(events: &[Emit]) -> Vec<(String, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            Emit::Removed { id, reason } => Some((id.clone(), reason.clone())),
            _ => None,
        })
        .collect()
}

fn upserted(events: &[Emit]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            Emit::Upsert(t) => Some(t.id.clone()),
            _ => None,
        })
        .collect()
}

fn out_of_scope(id: &str) -> (String, String) {
    (id.to_string(), "out_of_scope".to_string())
}

#[test]
fn s6_watch_removes_issues_that_lose_the_label_and_adds_ones_that_gain_it() {
    let mut mock = MockRepo::new();
    mock.add_open("loses label", &[SCOPE]); // #1
    mock.add_open("closed then loses", &[SCOPE]); // #2
    mock.add_open("gains label", &["bug"]); // #3
    mock.add_open("never in scope", &["bug"]); // #4
    let mut w = watch(mock, scoped());
    assert_eq!(w.snapshot_ids(), vec!["#1", "#2"]);

    {
        let mut m = w.mock();
        m.issue_mut(1).labels.clear();
        let i = m.issue_mut(2);
        i.labels.clear();
        i.state = "closed".into();
        i.state_reason = Some("completed".into());
        m.issue_mut(3).labels.push(SCOPE.into());
        m.issue_mut(4).title = "edited upstream".into();
    }
    let events = w.poll();
    let mut gone = removed(&events);
    gone.sort();
    assert_eq!(gone, vec![out_of_scope("#1"), out_of_scope("#2")]);
    assert_eq!(upserted(&events), vec!["#3"]);
    assert!(!format!("{events:?}").contains("\"#4\""), "{events:?}");
    assert!(w.poll().is_empty(), "settled");
}

#[test]
fn s6_watch_removes_a_listed_issue_without_the_label_on_a_filter_race() {
    let mut mock = MockRepo::new();
    mock.add_open("in", &[SCOPE]); // #1
    mock.add_open("out", &["bug"]); // #2
    mock.ignore_label_filter = true;
    let mut w = watch(mock, scoped());
    assert_eq!(w.snapshot_ids(), vec!["#1"]);
    w.mock().issue_mut(1).labels.clear();
    let events = w.poll();
    assert_eq!(removed(&events), vec![out_of_scope("#1")]);
    assert!(upserted(&events).is_empty());
}

// --- S7 relations across scope ---------------------------------------------

#[test]
fn s7_out_of_scope_blocker_keeps_dependent_blocked_until_closed_completed() {
    let mut mock = MockRepo::new();
    mock.add_open("dependent", &[SCOPE, "autobuild:ready"]); // #1
    mock.add_open("outside blocker", &["bug"]); // #2
    mock.add_blocker_edge(1, local(2));
    let mut w = watch(mock, scoped());
    let snap = match w.poll().as_slice() {
        [Emit::Snapshot(s)] => s.tickets.clone(),
        other => panic!("{other:#?}"),
    };
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].id, "#1");
    assert!(!snap[0].blockers_resolved);
    assert_eq!(snap[0].blocked_by, vec!["#2"]);

    {
        let mut m = w.mock();
        let b = m.issue_mut(2);
        b.state = "closed".into();
        b.state_reason = Some("not_planned".into());
    }
    for e in w.poll() {
        if let Emit::Upsert(t) = e {
            assert_eq!(t.id, "#1", "the blocker is never mirrored");
            assert!(!t.blockers_resolved);
        }
    }
    w.mock().issue_mut(2).state_reason = Some("completed".into());
    let events = w.poll();
    let ups: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Emit::Upsert(t) => Some(t.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ups.len(), 1, "{events:?}");
    assert_eq!(ups[0].id, "#1");
    assert!(ups[0].blockers_resolved);
    assert!(w.mock().writes().is_empty());
}

#[test]
fn s7_relations_may_cross_scope_without_writing_the_outside_issue() {
    let mut mock = MockRepo::new();
    mock.add_open("child", &[SCOPE]); // #1
    // An out-of-scope node parent carrying a stale reopened state label.
    mock.add_issue_with(
        "outside parent",
        "open",
        Some("reopened"),
        &["node", "autobuild:ready"],
        vec![
            Ev::Labeled("node".into()),
            Ev::Labeled("autobuild:ready".into()),
            Ev::Reopened,
        ],
    ); // #2
    mock.add_node("inside parent", &[SCOPE]); // #3
    mock.add_open("outside blocker", &["bug"]); // #4
    let mut t = harness(mock, scoped());

    let r = t.ok("ticket.update", json!({"id": "#1", "parent_id": "#2"}));
    assert_eq!(r["ticket"]["parent_id"], "#2");
    let r = t.ok("ticket.get", json!({"id": "#1"}));
    assert_eq!(r["ticket"]["parent_id"], "#2");
    let r = t.ok("ticket.update", json!({"id": "#1", "parent_id": "#3"}));
    assert_eq!(r["ticket"]["parent_id"], "#3");
    let r = t.ok("ticket.update", json!({"id": "#1", "parent_id": "#2"}));
    assert_eq!(r["ticket"]["parent_id"], "#2");
    let r = t.ok("ticket.update", json!({"id": "#1", "parent_id": null}));
    assert_eq!(r["ticket"]["parent_id"], Value::Null);

    let r = t.ok(
        "ticket.add_blocker",
        json!({"id": "#1", "blocker_id": "#4"}),
    );
    assert_eq!(r["ticket"]["blocked_by"], json!(["#4"]));
    assert_eq!(r["ticket"]["blockers_resolved"], false);
    let r = t.ok(
        "ticket.remove_blocker",
        json!({"id": "#1", "blocker_id": "#4"}),
    );
    assert_eq!(r["ticket"]["blocked_by"], json!([]));

    // The listing never shows the outside issues.
    assert_eq!(ids(&t.ok("ticket.list", json!({}))), vec!["#1", "#3"]);

    let m = t.mock();
    for outside in [2, 4] {
        assert!(
            m.requests("PATCH", &issue_path(outside)).is_empty(),
            "#{outside} is never written"
        );
    }
    assert_eq!(
        m.timeline_graphql_calls(),
        0,
        "the outside parent is never timeline-checked"
    );
    assert!(m.issue(2).labels.contains(&"autobuild:ready".to_string()));
}

// --- S8 config / validate ---------------------------------------------------

#[test]
fn s8_bad_scope_label_blocks_every_operation_and_validate_warns_when_missing() {
    for bad in ["autobuild:mine", "node", "priority:high", " padded", "a,b"] {
        let mut mock = MockRepo::new();
        mock.add_open("a", &["bug"]);
        let mut t = harness(mock, json!({ "scope_label": bad }));
        let (code, msg) = t.err("ticket.list", json!({}));
        assert_eq!(code, ERR_INVALID_INPUT, "{bad}");
        assert!(msg.contains("[tickets].scope_label"), "{bad}: {msg}");
        assert!(t.mock().log.is_empty(), "{bad}: no request");
    }

    let mut t = harness(MockRepo::new(), scoped());
    let v = t.ok("ticket.validate", json!({}));
    assert_eq!(v["ok"], true, "{v}");
    assert!(
        v["warnings"]
            .to_string()
            .contains("[tickets].scope_label `ab-managed` does not exist on octo/widgets"),
        "{v}"
    );
    let mut mock = MockRepo::new();
    mock.labels.push("AB-Managed".into());
    let mut t = harness(mock, scoped());
    let v = t.ok("ticket.validate", json!({}));
    assert!(!v["warnings"].to_string().contains("scope_label"), "{v}");
}

// --- S9 unset scope ---------------------------------------------------------

#[test]
fn s9_unset_scope_keeps_the_listing_url_unchanged() {
    let mut mock = MockRepo::new();
    mock.add_open("a", &["bug"]);
    let mut t = harness(mock, json!({}));
    assert_eq!(ids(&t.ok("ticket.list", json!({}))), vec!["#1"]);
    assert_eq!(t.mock().issue_list_variables()[0]["labels"], Value::Null);
    t.mock().queue_issue_list_reply(200, schema_unsupported());
    assert_eq!(ids(&t.ok("ticket.list", json!({}))), vec!["#1"]);
    let listing = t.mock().requests("GET", &format!("{REPO}/issues"))[0].clone();
    assert_eq!(
        listing.query,
        "state=open&sort=created&direction=asc&per_page=100"
    );
}

// --- S10 create: observed scope loss after the POST -------------------------

/// A scoped repository with an in-scope node parent (#1) and blocker (#2).
fn create_fixture() -> MockRepo {
    let mut mock = MockRepo::new();
    mock.add_node("parent", &[SCOPE]); // #1
    mock.add_open("blocker", &[SCOPE]); // #2
    mock
}

#[test]
fn s10_create_stops_when_the_parent_read_back_lost_the_label() {
    let mut mock = create_fixture();
    mock.sub_issue_post_race = true;
    let n = mock.next_number;
    let shared = shared(mock);
    // Removed after the POST, before the 422 read-back of the new issue.
    strip_scope_before(&shared, "POST", format!("{REPO}/issues/1/sub_issues"), 1, n);
    let mut t = harness_shared(shared, scoped());
    let (code, msg) = t.err(
        "ticket.create",
        json!({"title": "c", "body": "", "status": "ready", "parent_id": "#1", "blocked_by": ["#2"]}),
    );
    assert_eq!(code, ERR_NOT_FOUND, "{msg}");
    assert!(msg.contains("was created and left in triage"), "{msg}");
    assert!(msg.contains(&format!("#{n} lost the scope label")), "{msg}");
    let rest = after(&t.log(), &format!("GET /issues/{n}"));
    assert!(rest.is_empty(), "no write after the read-back: {rest:?}");
}

#[test]
fn s10_create_returns_no_ticket_when_the_final_re_fetch_lost_the_label() {
    let mock = create_fixture();
    let n = mock.next_number;
    let shared = shared(mock);
    strip_scope_before(&shared, "GET", issue_path(n), 1, n);
    let mut t = harness_shared(shared, scoped());
    let (code, msg) = t.err(
        "ticket.create",
        json!({"title": "c", "body": "", "status": "triage", "parent_id": "#1"}),
    );
    assert_eq!(code, ERR_NOT_FOUND, "{msg}");
    assert!(msg.contains("was created as triage, but"), "{msg}");
    let rest = after(&t.log(), &format!("GET /issues/{n}"));
    assert!(rest.is_empty(), "no hydration after the re-fetch: {rest:?}");
}

// --- S11 update: multi-step writes ------------------------------------------

#[test]
fn s11_reopen_two_step_stops_after_the_first_response_lost_the_label() {
    let mut mock = MockRepo::new();
    mock.add_closed("done", Some("completed"), &[SCOPE, "bug"]); // #1
    force_patch_labels(&mut mock, 1, 1, &["bug"]);
    let mut t = harness(mock, scoped());
    let (code, msg) = t.err("ticket.update", json!({"id": "#1", "status": "closed"}));
    assert_eq!(code, ERR_NOT_FOUND, "{msg}");
    assert!(
        msg.starts_with("#1: 1 of 2 writes applied (left reopened); #1 lost the scope label"),
        "{msg}"
    );
    assert_eq!(t.mock().requests("PATCH", &issue_path(1)).len(), 1);
}

#[test]
fn s11_parent_read_back_without_the_label_stops_before_any_patch() {
    let mut mock = MockRepo::new();
    mock.add_open("child", &[SCOPE]); // #1
    mock.add_node("parent", &[SCOPE]); // #2
    mock.sub_issue_post_race = true;
    let shared = shared(mock);
    strip_scope_before(&shared, "POST", format!("{REPO}/issues/2/sub_issues"), 1, 1);
    let mut t = harness_shared(shared, scoped());
    let (code, msg) = t.err(
        "ticket.update",
        json!({"id": "#1", "parent_id": "#2", "title": "renamed"}),
    );
    assert_eq!(code, ERR_NOT_FOUND, "{msg}");
    assert!(
        msg.starts_with("#1 parent set to #2 but update failed: #1 lost"),
        "{msg}"
    );
    assert!(t.mock().requests("PATCH", &issue_path(1)).is_empty());
}

#[test]
fn s11_title_edit_response_without_the_label_is_not_hydrated() {
    let mut mock = MockRepo::new();
    mock.add_open("a", &[SCOPE, "autobuild:ready"]); // #1
    let shared = shared(mock);
    strip_scope_before(&shared, "PATCH", issue_path(1), 1, 1);
    let mut t = harness_shared(shared, scoped());
    let (code, msg) = t.err("ticket.update", json!({"id": "#1", "title": "renamed"}));
    assert_eq!(code, ERR_NOT_FOUND);
    assert!(
        msg.contains("#1 lost the scope label `ab-managed`"),
        "{msg}"
    );
    assert!(
        !msg.contains("dropped"),
        "a removal is not a permissions problem: {msg}"
    );
    let rest = after(&t.log(), "PATCH /issues/1");
    assert!(rest.is_empty(), "no hydration: {rest:?}");
}

// --- S12 blockers ------------------------------------------------------------

#[test]
fn s12_heal_inside_the_window_re_adds_the_label() {
    let mut mock = MockRepo::new();
    stale(&mut mock, "target", &[SCOPE, "autobuild:ready"]); // #1
    mock.add_open("blocker", &[SCOPE]); // #2
    let shared = shared(mock);
    strip_scope_before(&shared, "PATCH", issue_path(1), 1, 1);
    let mut t = harness_shared(shared, scoped());
    t.ok(
        "ticket.add_blocker",
        json!({"id": "#1", "blocker_id": "#2"}),
    );
    // Documented TOCTOU limit: a labels-sending PATCH re-adds the label.
    assert_eq!(t.labels(1), vec![SCOPE.to_string()]);
}

#[test]
fn s12_blocker_re_fetch_without_the_label_returns_no_ticket() {
    let mut mock = MockRepo::new();
    mock.add_open("target", &[SCOPE]); // #1
    mock.add_open("blocker", &[SCOPE]); // #2
    let shared = shared(mock);
    strip_scope_before(
        &shared,
        "POST",
        format!("{REPO}/issues/1/dependencies/blocked_by"),
        1,
        1,
    );
    let mut t = harness_shared(shared, scoped());
    let (code, msg) = t.err(
        "ticket.add_blocker",
        json!({"id": "#1", "blocker_id": "#2"}),
    );
    assert_eq!(code, ERR_NOT_FOUND);
    assert!(
        msg.starts_with("#1: blocker #2 added, but #1 lost the scope label"),
        "{msg}"
    );
    let rest = after(&t.log(), "POST /issues/1/dependencies/blocked_by");
    assert_eq!(rest, vec!["GET /issues/1".to_string()], "no hydration");
}

// --- S13 read path -----------------------------------------------------------

#[test]
fn s13a_heal_response_missing_only_the_scope_label_is_out_of_scope() {
    let mut mock = MockRepo::new();
    stale(&mut mock, "stale", &[SCOPE, "other", "autobuild:ready"]); // #1
    mock.add_open("kept", &[SCOPE]); // #2
    // Every heal of #1 answers without the scope label (0 = every PATCH).
    force_patch_labels(&mut mock, 1, 0, &["other"]);
    let mut t = harness(mock, scoped());
    let list = t.ok("ticket.list", json!({}));
    assert_eq!(ids(&list), vec!["#2"]);
    assert_eq!(list["diagnostics"], json!([]), "no omitted diagnostic");
    let (code, _) = t.err("ticket.get", json!({"id": "#1"}));
    assert_eq!(code, ERR_NOT_FOUND);
}

#[test]
fn s13a_watch_removes_an_issue_whose_heal_lost_the_label() {
    let mut mock = MockRepo::new();
    // Fresh at first: the label is newer than the reopen.
    mock.add_issue_with(
        "reopened",
        "open",
        Some("reopened"),
        &[SCOPE, "other", "autobuild:ready"],
        vec![Ev::Reopened, Ev::Labeled("autobuild:ready".into())],
    ); // #1
    let mut w = watch(mock, scoped());
    assert_eq!(w.snapshot_ids(), vec!["#1"]);
    {
        let mut m = w.mock();
        m.issue_mut(1).timeline = vec![Ev::Labeled("autobuild:ready".into()), Ev::Reopened];
        m.bump_etag(&issue_path(1));
        force_patch_labels(&mut m, 1, 1, &["other"]);
    }
    let events = w.poll();
    assert_eq!(removed(&events), vec![out_of_scope("#1")], "{events:?}");
    assert!(!format!("{events:?}").contains("omitted"), "{events:?}");
}

#[test]
fn s13b_heal_response_dropping_every_label_fails_the_read() {
    for labels in [
        &[SCOPE, "other", "autobuild:ready"][..],
        &[SCOPE, "autobuild:ready"][..],
    ] {
        // (b) and (c): the second is the ambiguous scope-only case.
        let mut mock = MockRepo::new();
        stale(&mut mock, "stale", labels); // #1
        force_patch_labels(&mut mock, 1, 1, &[]);
        let mut t = harness(mock, scoped());
        let (code, msg) = t.err("ticket.list", json!({}));
        assert_eq!(code, ERR_AUTH_OR_PERMISSION, "{labels:?}: {msg}");
        assert!(msg.contains("label changes were dropped"), "{msg}");
    }
}

#[test]
fn s13_watch_detail_re_read_without_the_label_removes_without_timeline() {
    let mut mock = MockRepo::new();
    mock.add_issue_with(
        "reopened",
        "open",
        Some("reopened"),
        &[SCOPE, "autobuild:ready"],
        vec![Ev::Reopened, Ev::Labeled("autobuild:ready".into())],
    ); // #1
    let mut w = watch(mock, scoped());
    // The first poll re-reads the detail once; the second re-read loses it.
    let shared = w.mock.clone();
    strip_scope_before(&shared, "GET", issue_path(1), 2, 1);
    assert_eq!(w.snapshot_ids(), vec!["#1"]);
    let graphql = w.mock().timeline_graphql_calls();
    let events = w.poll();
    assert_eq!(removed(&events), vec![out_of_scope("#1")], "{events:?}");
    assert_eq!(
        w.mock().timeline_graphql_calls(),
        graphql,
        "no timeline check"
    );
    assert!(w.mock().writes().is_empty(), "no heal");
}

// --- S14 the unobserved window ------------------------------------------------

#[test]
fn s14_removal_between_target_read_and_a_labels_patch_is_overwritten() {
    let mut mock = MockRepo::new();
    mock.add_open("a", &[SCOPE, "autobuild:ready"]); // #1
    let shared = shared(mock);
    strip_scope_before(&shared, "PATCH", issue_path(1), 1, 1);
    let mut t = harness_shared(shared, scoped());
    let r = t.ok(
        "ticket.update",
        json!({"id": "#1", "status": "in_progress"}),
    );
    assert_eq!(r["ticket"]["status"], "in_progress");
    // Documented: the PATCH sends the full label set, which re-adds it.
    assert!(t.has_scope(1));
}

// --- S15 create: label-verification precedence --------------------------------

/// The create used by S15: a parent and a blocker so "no later writes" is
/// meaningful.
fn s15_create(status: &str) -> Value {
    json!({"title": "c", "body": "", "status": status, "parent_id": "#1", "blocked_by": ["#2"]})
}

#[track_caller]
fn assert_nothing_after(t: &T, entry: &str) {
    let rest = after(&t.log(), entry);
    assert!(rest.is_empty(), "nothing after `{entry}`: {rest:?}");
}

#[test]
fn s15a_scope_only_create_with_every_label_dropped_is_a_permissions_error() {
    let mut mock = create_fixture();
    mock.drop_label_writes = true;
    let mut t = harness(mock, scoped());
    let (code, msg) = t.err("ticket.create", s15_create("triage"));
    assert_eq!(code, ERR_AUTH_OR_PERMISSION, "{msg}");
    assert!(
        msg.contains("labels were dropped on created issue"),
        "{msg}"
    );
    assert_nothing_after(&t, "POST /issues");
}

#[test]
fn s15b_create_response_missing_only_the_scope_label_is_out_of_scope() {
    let mut mock = create_fixture();
    let n = mock.next_number;
    mock.force_reply(
        "POST",
        &format!("{REPO}/issues"),
        1,
        201,
        Vec::new(),
        json!({
            "number": n, "id": 7000 + n, "title": "c", "state": "open",
            "labels": [{"name": "other"}],
            "html_url": format!("https://github.com/octo/widgets/issues/{n}"),
        }),
    );
    mock.forced.last_mut().unwrap().exact = true;
    let mut t = harness(
        mock,
        json!({ "scope_label": SCOPE, "create_labels": ["other"] }),
    );
    let (code, msg) = t.err("ticket.create", s15_create("triage"));
    assert_eq!(code, ERR_NOT_FOUND, "{msg}");
    assert!(
        msg.contains(&format!(
            "#{n} (https://github.com/octo/widgets/issues/{n}) was created, but GitHub's response lacks the scope label `ab-managed`"
        )),
        "{msg}"
    );
    assert_nothing_after(&t, "POST /issues");
}

#[test]
fn s15c_create_with_every_label_dropped_is_a_permissions_error() {
    let mut mock = create_fixture();
    mock.drop_label_writes = true;
    let mut t = harness(
        mock,
        json!({ "scope_label": SCOPE, "create_labels": ["other"] }),
    );
    let (code, msg) = t.err("ticket.create", s15_create("triage"));
    assert_eq!(code, ERR_AUTH_OR_PERMISSION, "{msg}");
    assert!(
        msg.contains("labels were dropped on created issue"),
        "{msg}"
    );
    assert_nothing_after(&t, "POST /issues");
}

#[test]
fn s15d_create_and_close_label_precedence() {
    // Every label dropped on close: -32004.
    let mut mock = create_fixture();
    mock.drop_labels_on_close = true;
    let n = mock.next_number;
    let mut t = harness(
        mock,
        json!({ "scope_label": SCOPE, "create_labels": ["other"] }),
    );
    let (code, msg) = t.err("ticket.create", s15_create("done"));
    assert_eq!(code, ERR_AUTH_OR_PERMISSION, "{msg}");
    assert!(msg.contains("label changes were dropped"), "{msg}");
    assert_nothing_after(&t, &format!("PATCH /issues/{n}"));

    // Only the scope label missing from the close response: -32001.
    let mut mock = create_fixture();
    let n = mock.next_number;
    mock.force_reply(
        "PATCH",
        &issue_path(n),
        1,
        200,
        Vec::new(),
        json!({
            "number": n, "id": 7000 + n, "title": "c", "state": "closed",
            "state_reason": "completed", "labels": [{"name": "other"}],
            "html_url": format!("https://github.com/octo/widgets/issues/{n}"),
        }),
    );
    let mut t = harness(
        mock,
        json!({ "scope_label": SCOPE, "create_labels": ["other"] }),
    );
    let (code, msg) = t.err("ticket.create", s15_create("done"));
    assert_eq!(code, ERR_NOT_FOUND, "{msg}");
    assert!(msg.contains("was created and closed, but"), "{msg}");
    assert!(msg.contains("lost the scope label"), "{msg}");
    assert_nothing_after(&t, &format!("PATCH /issues/{n}"));
}

// --- S16 run_patch with labels -------------------------------------------------

#[test]
fn s16_label_patch_precedence() {
    // [other] back for [other, scope]: scope loss; the second step never runs.
    let mut mock = MockRepo::new();
    mock.add_closed("done", Some("completed"), &[SCOPE, "bug"]); // #1
    force_patch_labels(&mut mock, 1, 1, &["other"]);
    let mut t = harness(mock, scoped());
    let (code, msg) = t.err(
        "ticket.update",
        json!({"id": "#1", "status": "ready", "labels": ["other"]}),
    );
    assert_eq!(code, ERR_NOT_FOUND, "{msg}");
    assert!(
        msg.contains("1 of 2 writes applied (left reopened)"),
        "{msg}"
    );
    assert_eq!(t.mock().requests("PATCH", &issue_path(1)).len(), 1);

    // [] back for [other, scope]: dropped labels.
    let mut mock = MockRepo::new();
    mock.add_open("triage", &[SCOPE, "bug"]); // #1
    force_patch_labels(&mut mock, 1, 1, &[]);
    let mut t = harness(mock, scoped());
    let (code, msg) = t.err("ticket.update", json!({"id": "#1", "labels": ["other"]}));
    assert_eq!(code, ERR_AUTH_OR_PERMISSION, "{msg}");
    assert!(msg.contains("label changes were dropped"), "{msg}");

    // [] back for exactly [scope]: ambiguous, reported as dropped labels.
    let mut mock = MockRepo::new();
    mock.add_open("triage", &[SCOPE, "bug"]); // #1
    force_patch_labels(&mut mock, 1, 1, &[]);
    let mut t = harness(mock, scoped());
    let (code, msg) = t.err("ticket.update", json!({"id": "#1", "labels": []}));
    assert_eq!(code, ERR_AUTH_OR_PERMISSION, "{msg}");
    let sent = t.mock().requests("PATCH", &issue_path(1))[0]
        .body
        .clone()
        .unwrap();
    assert_eq!(sent["labels"], json!([SCOPE]));
}
