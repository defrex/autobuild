//! Every one-shot `ticket.list` reads the issues-only GraphQL
//! `repository.issues` connection (`query AbIssueList`) instead of paging
//! REST `GET /issues`, which also returns pull requests, and takes each
//! issue's blockers inline from `blockedBy(first: 20)` instead of one
//! `GET …/dependencies/blocked_by` per issue (tickets.md §5.2).
//!
//! Covered: request counts, inline blocker hydration and its REST fallbacks
//! (truncated or `null`-node connections), parity with the REST fallback and
//! `ticket.get` (canonical blocker order included), pagination, duplicate
//! reconciliation, the narrow schema-error fallback, error propagation
//! (fatal relation reads included) and fail-closed response validation.

mod support;

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, MutexGuard, OnceLock};

use ab_github::EnvSource;
use ab_github::testing::{FakeCommandRunner, ManualClock};
use ab_ticket_protocol::{ERR_AUTH_OR_PERMISSION, ERR_RATE_LIMITED, ERR_UPSTREAM_ERROR};
use ab_tickets_github::mapping::{Issue, graphql_issue_to_rest};
use ab_tickets_github::{Deps, Session};
use serde_json::{Value, json};
use support::mock_github::{MockReply, MockRepo, Shared, fake_transport, local, lock, shared};

const NOW: u64 = 1_700_000_000;
const REPO: &str = "/repos/octo/widgets";
const SCOPE: &str = "ab-managed";

struct T {
    session: Session,
    mock: Shared,
    next_id: i64,
}

fn harness(mock: MockRepo, config: Value) -> T {
    harness_shared(shared(mock), config)
}

fn harness_shared(mock: Shared, mut config: Value) -> T {
    let env: HashMap<String, String> =
        HashMap::from([("GITHUB_TOKEN".to_string(), "test-token".to_string())]);
    let env: Arc<dyn EnvSource> = Arc::new(env);
    let runner = Arc::new(FakeCommandRunner::new());
    runner.push_error(io::ErrorKind::NotFound, "no gh");
    let deps = Deps {
        env,
        runner,
        clock: Arc::new(ManualClock::at_epoch_secs(NOW)),
        transport: fake_transport(mock.clone()),
        on_fatal: Arc::new(|_| {}),
    };
    config["adapter"] = json!({"repo": "octo/widgets"});
    let mut t = T {
        session: Session::new(deps),
        mock,
        next_id: 1,
    };
    let init = t.call(
        "initialize",
        json!({
            "protocol_version": 1,
            "repo_root": "/nonexistent/repo",
            "base_branch": "main",
            "config": config,
        }),
    );
    assert!(init.get("error").is_none(), "{init}");
    t
}

fn unscoped() -> Value {
    json!({})
}

fn scoped() -> Value {
    json!({ "scope_label": SCOPE })
}

impl T {
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let out = self
            .session
            .handle_line(line.to_string().as_bytes())
            .unwrap();
        serde_json::from_str(&out).unwrap()
    }

    fn list(&mut self, params: Value) -> Value {
        let r = self.call("ticket.list", params);
        assert!(r.get("error").is_none(), "{r}");
        r["result"].clone()
    }

    /// `(code, message, data)` of a failed `ticket.list`.
    fn list_err(&mut self, params: Value) -> (i64, String, Value) {
        let r = self.call("ticket.list", params);
        let e = r
            .get("error")
            .unwrap_or_else(|| panic!("expected an error: {r}"));
        (
            e["code"].as_i64().unwrap(),
            e["message"].as_str().unwrap_or_default().to_string(),
            e.get("data").cloned().unwrap_or(Value::Null),
        )
    }

    fn get(&mut self, id: &str) -> Value {
        let r = self.call("ticket.get", json!({"id": id}));
        assert!(r.get("error").is_none(), "{r}");
        r["result"]["ticket"].clone()
    }

    fn mock(&self) -> MutexGuard<'_, support::mock_github::MockRepo> {
        lock(&self.mock)
    }

    /// REST issue listings (`GET /repos/o/r/issues?…`) as their `state`.
    fn rest_listings(&self) -> Vec<String> {
        self.mock()
            .log
            .iter()
            .filter(|l| l.method == "GET" && l.path == format!("{REPO}/issues"))
            .map(|l| {
                l.query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("state="))
                    .unwrap_or("")
                    .to_string()
            })
            .collect()
    }

    fn total_requests(&self) -> usize {
        self.mock().log.len()
    }

    /// Paths of `GET …/issues/{n}/dependencies/blocked_by` requests.
    fn dependency_reads(&self) -> Vec<String> {
        self.mock()
            .requests("GET", "/dependencies/blocked_by")
            .into_iter()
            .map(|l| l.path)
            .collect()
    }
}

fn deps_path(n: u64) -> String {
    format!("{REPO}/issues/{n}/dependencies/blocked_by")
}

/// The listed ticket `id`.
fn ticket(list: &Value, id: &str) -> Value {
    list["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id)
        .unwrap_or_else(|| panic!("{id} missing: {list}"))
        .clone()
}

fn ids(list: &Value) -> Vec<String> {
    list["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_string())
        .collect()
}

/// The GraphQL static-validation reply an older GHES gives for a field its
/// schema lacks: no `data`, no `type`, `extensions.code`.
fn schema_error(code: &str) -> Value {
    json!({"errors": [{
        "path": ["query AbIssueList", "repository", "issues", "nodes", "issueDependenciesSummary"],
        "extensions": {"code": code, "typeName": "Issue", "fieldName": "issueDependenciesSummary"},
        "locations": [{"line": 1, "column": 400}],
        "message": "Field 'issueDependenciesSummary' doesn't exist on type 'Issue'",
    }]})
}

fn force_fallback(m: &mut MockRepo) {
    m.queue_issue_list_reply(200, schema_error("undefinedField"));
}

/// A repository covering every mapped field and each ordering hazard. Label
/// creation order (`zeta`, `alpha`, `mid`) differs from both the applied
/// order (`mid`, `zeta`, `alpha`) and name order; GitHub serves creation
/// order on REST and GraphQL alike.
fn parity_repo() -> MockRepo {
    let mut m = MockRepo::new();
    m.create_labels(&["zeta", "alpha", "mid"]);
    let ordered = m.add_open("order", &["mid", "zeta", "alpha", "autobuild:ready"]); // 1
    m.assign(ordered, &["zed", "amy"]);
    let dropped = m.add_closed(
        "dropped",
        Some("not_planned"),
        &["alpha", "priority:high", SCOPE],
    ); // 2
    m.assign(dropped, &["octocat", "amy"]);
    m.add_closed("dup", Some("duplicate"), &["zeta", SCOPE]); // 3
    m.add_issue_with(
        "reopened",
        "open",
        Some("reopened"),
        &[SCOPE],
        vec![support::mock_github::Ev::Reopened],
    ); // 4
    let parent = m.add_node("parent", &[SCOPE]); // 5
    let child = m.add_closed("child", Some("completed"), &[SCOPE, "mid"]); // 6
    m.set_parent(child, parent);
    let blocker = m.add_open("blocker", &["autobuild:in-progress", SCOPE]); // 7
    let blocked = m.add_closed("blocked done", Some("completed"), &[SCOPE]); // 8
    m.add_blocker_edge(blocked, local(blocker));
    let open_blocked = m.add_open("blocked icebox", &["autobuild:icebox", SCOPE]); // 9
    m.add_blocker_edge(open_blocked, local(dropped));
    m.add_pr("an open pr"); // 10
    let pr = m.add_pr("a closed pr"); // 11
    m.issue_mut(pr).state = "closed".into();
    m.add_closed("plain closed", None, &[]); // 12
    let many: Vec<String> = (0..101).map(|i| format!("l{i:03}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let mut with_scope = many.clone();
    with_scope.push(SCOPE);
    m.add_closed("label overflow", Some("completed"), &with_scope); // 13
    let crowd = m.add_closed("assignee overflow", Some("completed"), &[SCOPE]); // 14
    let logins: Vec<String> = (0..21).map(|i| format!("user{i:02}")).collect();
    let logins: Vec<&str> = logins.iter().map(String::as_str).collect();
    m.assign(crowd, &logins);
    m.add_closed("weird", Some("mystery"), &["priority:low"]); // 15
    // Blockers added out of canonical order, foreign ones included, with
    // resolved (closed completed / no reason) and unresolved (open,
    // not_planned, foreign) members.
    let other = m.add_foreign("other/repo", 7, "foreign done", "closed", Some("completed"));
    let alpha = m.add_foreign("Alpha/lib", 3, "foreign open", "open", None);
    let multi = m.add_open("multi blocked", &["autobuild:ready", SCOPE]); // 16
    for k in [local(12), other, local(7), alpha, local(2)] {
        m.add_blocker_edge(multi, k);
    }
    let closed_multi = m.add_closed("closed multi", Some("completed"), &[SCOPE]); // 17
    for k in [local(9), local(1)] {
        m.add_blocker_edge(closed_multi, k);
    }
    m
}

const LIST_VARIANTS: [(&str, &str); 7] = [
    ("default", r#"{}"#),
    ("ready", r#"{"status": "ready"}"#),
    ("triage", r#"{"status": "triage"}"#),
    ("include_closed", r#"{"include_closed": true}"#),
    ("done", r#"{"status": "done"}"#),
    ("closed", r#"{"status": "closed"}"#),
    (
        "done_include_closed",
        r#"{"status": "done", "include_closed": true}"#,
    ),
];

// --- request counts --------------------------------------------------------

/// A repository with many closed PRs: the GraphQL listing never pages them.
fn pr_heavy_repo() -> MockRepo {
    let mut m = MockRepo::new();
    for i in 0..250 {
        let n = m.add_pr(&format!("closed pr {i}"));
        m.issue_mut(n).state = "closed".into();
    }
    for i in 0..3 {
        m.add_pr(&format!("open pr {i}"));
    }
    m.add_open("open triage", &[]);
    m.add_open("open ready", &["autobuild:ready"]);
    m.add_closed("done", Some("completed"), &["bug"]);
    let dropped = m.add_closed("dropped", Some("not_planned"), &["priority:high"]);
    m.assign(dropped, &["octocat"]);
    let parent = m.add_node("closed node", &[]);
    m.issue_mut(parent).state = "closed".into();
    m.issue_mut(parent).state_reason = Some("completed".into());
    let child = m.add_closed("child", Some("completed"), &[]);
    m.set_parent(child, parent);
    let blocker = m.add_open("blocker", &[]);
    let blocked = m.add_closed("blocked", Some("completed"), &[]);
    m.add_blocker_edge(blocked, local(blocker));
    m
}

#[test]
fn closed_listings_skip_closed_prs_with_one_graphql_request() {
    for params in [json!({"include_closed": true}), json!({"status": "done"})] {
        let mut fallback = pr_heavy_repo();
        force_fallback(&mut fallback);
        let mut base = harness(fallback, unscoped());
        let want = base.list(params.clone());
        let b = base.total_requests();
        let p = base.rest_listings().len();
        assert!(p >= 3, "the REST baseline pages through the PRs: {p}");
        assert_eq!(
            base.mock().issue_list_graphql_calls(),
            1,
            "the rejected query"
        );

        let d = base.dependency_reads().len();
        assert!(d > 0, "the REST baseline reads blockers per issue");

        let mut t = harness(pr_heavy_repo(), unscoped());
        let got = t.list(params.clone());
        assert_eq!(got, want, "{params}");
        assert!(t.rest_listings().is_empty(), "{:?}", t.mock().request_log());
        assert_eq!(t.mock().issue_list_graphql_calls(), 1);
        // Only the baseline's P REST listing pages and D dependency reads
        // are gone (its one rejected GraphQL request stands in for the
        // successful one).
        assert!(t.dependency_reads().is_empty(), "{params}");
        assert_eq!(t.total_requests(), b - p - d, "{params}");
        assert_eq!(t.total_requests(), 1, "{:?}", t.mock().request_log());
    }
}

#[test]
fn open_listings_use_graphql() {
    for params in [
        json!({}),
        json!({"status": "ready"}),
        json!({"status": "triage"}),
    ] {
        let mut fallback = pr_heavy_repo();
        force_fallback(&mut fallback);
        let mut base = harness(fallback, unscoped());
        let want = base.list(params.clone());
        assert_eq!(base.rest_listings(), ["open"], "{params}");

        let mut t = harness(pr_heavy_repo(), unscoped());
        let got = t.list(params.clone());
        assert_eq!(got, want, "{params}");
        assert!(t.rest_listings().is_empty(), "{params}");
        assert_eq!(t.mock().issue_list_graphql_calls(), 1, "{params}");
        assert_eq!(
            t.mock().issue_list_variables()[0]["states"],
            json!(["OPEN"]),
            "{params}"
        );
        assert!(t.dependency_reads().is_empty(), "{params}");
    }
}

// --- inline blocker hydration ----------------------------------------------

/// About 150 issues over two pages, most of them blocked through complete
/// inline connections: local open, closed completed, closed not_planned and
/// foreign blockers, several per issue, added out of number order. No
/// parents, reopen checks or overflows, so the listing pages are the only
/// requests.
fn blocked_repo() -> MockRepo {
    let mut m = MockRepo::new();
    let other = m.add_foreign("other/repo", 7, "foreign done", "closed", Some("completed"));
    let alpha = m.add_foreign("Alpha/lib", 3, "foreign open", "open", None);
    for i in 1..=150u64 {
        let title = format!("issue {i}");
        match i % 6 {
            0 | 3 => m.add_closed(&title, Some("completed"), &[]),
            2 => m.add_closed(&title, Some("not_planned"), &[]),
            5 => m.add_open(&title, &["autobuild:ready"]),
            _ => m.add_open(&title, &[]),
        };
        if i > 3 && i % 9 != 0 {
            m.add_blocker_edge(i, local(i - 1));
            m.add_blocker_edge(i, local(i - 3));
        }
        if i % 4 == 0 {
            m.add_blocker_edge(i, other.clone());
        }
        if i % 10 == 0 {
            m.add_blocker_edge(i, alpha.clone());
        }
    }
    m
}

#[test]
fn list_hydrates_blockers_without_per_issue_requests() {
    for params in [
        json!({}),
        json!({"include_closed": true}),
        json!({"status": "ready"}),
        json!({"status": "triage"}),
        json!({"status": "done"}),
        json!({"status": "closed"}),
    ] {
        let mut fallback = blocked_repo();
        force_fallback(&mut fallback);
        let mut base = harness(fallback, unscoped());
        let want = base.list(params.clone());
        assert!(!base.dependency_reads().is_empty(), "{params}");

        let mut t = harness(blocked_repo(), unscoped());
        let got = t.list(params.clone());
        assert_eq!(got, want, "{params}");
        assert!(!ids(&got).is_empty(), "{params}");
        assert!(t.dependency_reads().is_empty(), "{params}");
        assert!(t.rest_listings().is_empty(), "{params}");
        let pages = t.mock().issue_list_graphql_calls();
        assert_eq!(t.total_requests(), pages, "{:?}", t.mock().request_log());
    }
    let mut t = harness(blocked_repo(), unscoped());
    let all = t.list(json!({"include_closed": true}));
    assert_eq!(t.mock().issue_list_graphql_calls(), 2);
    assert_eq!(ids(&all).len(), 150);
    // #40: open #37, closed-completed #39, foreign blockers.
    let tk = ticket(&all, "#40");
    assert_eq!(
        tk["blocked_by"],
        json!(["#37", "#39", "Alpha/lib#3", "other/repo#7"])
    );
    assert_eq!(
        tk["unresolved_blockers"],
        json!(["#37", "Alpha/lib#3", "other/repo#7"])
    );
    // #9's edges were skipped.
    assert_eq!(ticket(&all, "#9")["blocked_by"], json!([]));
    // #15: #12 (closed done), #14 (closed not_planned stays unresolved).
    assert_eq!(ticket(&all, "#15")["unresolved_blockers"], json!(["#14"]));
}

/// A repository whose #22 has 21 blockers (one more than `blockedBy(first:
/// 20)` returns) and whose #23 has a blocker hidden from the token.
fn overflow_blockers_repo() -> MockRepo {
    let mut m = MockRepo::new();
    for i in 0..21 {
        m.add_open(&format!("b{i}"), &[]); // 1..=21
    }
    let crowded = m.add_open("21 blockers", &["autobuild:ready"]); // 22
    for b in (1..=21).rev() {
        m.add_blocker_edge(crowded, local(b));
    }
    let hidden = m.add_closed("hidden blocker", Some("completed"), &[]); // 23
    m.add_blocker_edge(hidden, local(2));
    m.add_blocker_edge(hidden, local(1));
    m.null_blocker_nodes.push((hidden, local(1)));
    m
}

#[test]
fn truncated_or_null_blocker_connections_read_rest() {
    let mut t = harness(overflow_blockers_repo(), unscoped());
    let got = t.list(json!({"include_closed": true}));
    assert_eq!(
        t.dependency_reads(),
        [deps_path(22), deps_path(23)],
        "exactly the two incomplete connections, once each"
    );
    let want: Vec<String> = (1..=21).map(|n| format!("#{n}")).collect();
    assert_eq!(ticket(&got, "#22")["blocked_by"], json!(want));
    assert_eq!(ticket(&got, "#23")["blocked_by"], json!(["#1", "#2"]));
    for id in ["#22", "#23"] {
        assert_eq!(t.get(id), ticket(&got, id), "{id}");
    }
}

/// Builds `AbIssueList` pages by hand: `#1` (blocked) appears on both pages.
fn repeated_blocked_repo() -> MockRepo {
    let mut m = MockRepo::new();
    let target = m.add_open("target", &[]); // 1
    let b2 = m.add_open("b2", &[]); // 2
    let b3 = m.add_closed("b3", Some("completed"), &[]); // 3
    m.add_blocker_edge(target, local(b2));
    m.add_blocker_edge(target, local(b3));
    m
}

/// `#1`'s node with its `blockedBy` replaced.
fn with_blockers(m: &MockRepo, total: u64, blockers: &[u64]) -> Value {
    node_with(m, 1, |v| {
        let nodes: Vec<Value> = blockers
            .iter()
            .map(|b| {
                let i = m.issue(*b);
                json!({
                    "number": b, "databaseId": i.id,
                    "state": i.state.to_uppercase(),
                    "stateReason": i.state_reason.as_ref().map(|r| r.to_uppercase()),
                    "url": format!("https://github.com/octo/widgets/issues/{b}"),
                    "repository": {"nameWithOwner": "octo/widgets"},
                })
            })
            .collect();
        v["blockedBy"] = json!({"totalCount": total, "nodes": nodes});
    })
}

#[test]
fn repeated_node_blockers_follow_the_later_read() {
    // (page 1 copy, page 2 copy, expected blocked_by, REST read expected)
    type Copy = (u64, &'static [u64]);
    let cases: [(&str, Copy, Copy, &[&str], bool); 3] = [
        ("later complete wins", (1, &[2]), (1, &[3]), &["#3"], false),
        (
            "later truncated defers to REST",
            (1, &[2]),
            (21, &[3]),
            &["#2", "#3"],
            true,
        ),
        (
            "earlier truncated, later complete",
            (21, &[2]),
            (1, &[3]),
            &["#3"],
            false,
        ),
    ];
    for (name, first, second, want, rest) in cases {
        let mut m = repeated_blocked_repo();
        let n2 = node_with(&m, 2, |_| {});
        let n3 = node_with(&m, 3, |_| {});
        let p1 = page(
            vec![with_blockers(&m, first.0, first.1), n2, n3],
            true,
            json!("c:3"),
        );
        let p2 = page(
            vec![with_blockers(&m, second.0, second.1)],
            false,
            json!("c:4"),
        );
        m.queue_issue_list_reply(200, p1);
        m.queue_issue_list_reply(200, p2);
        let mut t = harness(m, unscoped());
        let got = t.list(json!({}));
        assert_eq!(ids(&got), ["#1", "#2"], "{name}");
        assert_eq!(ticket(&got, "#1")["blocked_by"], json!(want), "{name}");
        let reads = t.dependency_reads();
        if rest {
            assert_eq!(reads, [deps_path(1)], "{name}");
        } else {
            assert!(reads.is_empty(), "{name}: {reads:?}");
        }
    }
}

// --- parity ----------------------------------------------------------------

#[test]
fn graphql_listing_matches_the_rest_fallback_and_ticket_get() {
    for config in [unscoped(), scoped()] {
        for (name, params) in LIST_VARIANTS {
            let params: Value = serde_json::from_str(params).unwrap();
            let mut fallback = parity_repo();
            force_fallback(&mut fallback);
            let mut base = harness(fallback, config.clone());
            let want = base.list(params.clone());
            assert_eq!(base.rest_listings().len(), 1, "{name}: fell back once");

            let mut t = harness(parity_repo(), config.clone());
            let got = t.list(params.clone());
            assert_eq!(got, want, "{name} {config}");
            assert!(t.rest_listings().is_empty(), "{name}");
            assert!(!ids(&got).is_empty(), "{name}: the fixture yields tickets");

            for ticket in got["tickets"].as_array().unwrap() {
                let id = ticket["id"].as_str().unwrap();
                assert_eq!(&t.get(id), ticket, "{name} {config}: get {id}");
            }
        }
    }
}

#[test]
fn parity_fixture_exercises_order_overflow_and_relations() {
    let mut t = harness(parity_repo(), unscoped());
    let got = t.list(json!({"include_closed": true}));
    let by_id = |id: &str| {
        got["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id)
            .unwrap_or_else(|| panic!("{id} missing: {got}"))
            .clone()
    };
    // Creation order, neither applied nor name order; assignees as stored.
    assert_eq!(by_id("#1")["labels"], json!(["zeta", "alpha", "mid"]));
    assert_eq!(by_id("#1")["assignees"], json!(["zed", "amy"]));
    assert_eq!(by_id("#2")["status"], "closed");
    assert_eq!(by_id("#2")["priority"], "high");
    assert_eq!(by_id("#3")["status"], "closed");
    assert_eq!(by_id("#6")["parent_id"], "#5");
    assert_eq!(by_id("#5")["kind"], "node");
    assert_eq!(by_id("#8")["blocked_by"], json!(["#7"]));
    assert_eq!(by_id("#9")["blocked_by"], json!(["#2"]));
    assert_eq!(by_id("#13")["labels"].as_array().unwrap().len(), 102);
    assert_eq!(by_id("#14")["assignees"].as_array().unwrap().len(), 21);
    // Canonical blocker order: local by number, then foreign by owner/repo.
    assert_eq!(
        by_id("#16")["blocked_by"],
        json!(["#2", "#7", "#12", "Alpha/lib#3", "other/repo#7"])
    );
    assert_eq!(
        by_id("#16")["unresolved_blockers"],
        json!(["#2", "#7", "Alpha/lib#3", "other/repo#7"])
    );
    assert_eq!(by_id("#17")["blocked_by"], json!(["#1", "#9"]));
    assert_eq!(by_id("#17")["unresolved_blockers"], json!(["#1", "#9"]));
    assert!(t.dependency_reads().is_empty(), "every connection complete");
    assert!(
        !ids(&got).iter().any(|i| i == "#10" || i == "#11"),
        "no PRs"
    );
    // Exactly the two overflowing nodes were re-read over REST.
    let reread: BTreeSet<String> = t
        .mock()
        .request_log()
        .into_iter()
        .filter(|l| l == "GET /issues/13" || l == "GET /issues/14")
        .collect();
    assert_eq!(
        reread,
        BTreeSet::from(["GET /issues/13".into(), "GET /issues/14".into()])
    );
    assert_eq!(
        t.mock()
            .request_log()
            .iter()
            .filter(|l| *l == "GET /issues/13")
            .count(),
        1
    );
}

#[test]
fn overflow_reread_that_finds_the_issue_gone_omits_it() {
    let mut m = MockRepo::new();
    m.add_closed("kept", Some("completed"), &[]); // 1
    let many: Vec<String> = (0..101).map(|i| format!("l{i:03}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let gone = m.add_closed("deleted mid-list", Some("completed"), &many); // 2
    m.force_exact("GET", &format!("{REPO}/issues/{gone}"), 0, 404);
    let mut t = harness(m, unscoped());
    let got = t.list(json!({"include_closed": true}));
    assert_eq!(ids(&got), ["#1"]);
    assert_eq!(got["diagnostics"], json!([]));
    assert!(t.mock().logged("GET /issues/2"));
}

#[test]
fn overflow_reread_errors_propagate() {
    let mut m = MockRepo::new();
    let many: Vec<String> = (0..101).map(|i| format!("l{i:03}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let n = m.add_closed("overflow", Some("completed"), &many);
    m.force_exact("GET", &format!("{REPO}/issues/{n}"), 0, 401);
    let mut t = harness(m, unscoped());
    let (code, msg, _) = t.list_err(json!({"include_closed": true}));
    assert_eq!(code, ERR_AUTH_OR_PERMISSION, "{msg}");
}

/// Every mock issue's GraphQL node decodes to the same [`Issue`] as its REST
/// JSON (labels/assignees/summaries/URLs included).
#[test]
fn graphql_nodes_decode_to_the_rest_issue() {
    let m = parity_repo();
    for i in m.issues.values().filter(|i| !i.is_pr) {
        let mut rest: Issue = serde_json::from_value(m.issue_value(i.number)).unwrap();
        let g = graphql_issue_to_rest(&m.issue_graphql_node(i)).unwrap();
        let mut got: Issue = serde_json::from_value(g.rest).unwrap();
        if g.overflow {
            assert!(i.labels.len() > 100 || i.assignees.len() > 20);
            // Truncated connections: only the REST re-read is exact.
            got.labels = rest.labels.clone();
            got.assignees = rest.assignees.clone();
        }
        // GraphQL `body` is non-null (`""` when empty); REST may send null.
        rest.body = Some(rest.body.unwrap_or_default());
        assert_eq!(got, rest, "#{}", i.number);
    }
}

// --- pagination and duplicates ---------------------------------------------

#[test]
fn pages_follow_end_cursor_in_order() {
    let mut m = MockRepo::new();
    for i in 0..150 {
        m.add_closed(&format!("c{i}"), Some("completed"), &[]);
    }
    let mut t = harness(m, unscoped());
    let got = t.list(json!({"status": "done"}));
    let want: Vec<String> = (1..=150).map(|n| format!("#{n}")).collect();
    assert_eq!(ids(&got), want);
    let vars = t.mock().issue_list_variables();
    assert_eq!(vars.len(), 2);
    assert_eq!(vars[0]["cursor"], Value::Null);
    assert_eq!(vars[1]["cursor"], "c:100", "page 1's endCursor");
    assert_eq!(vars[0]["states"], json!(["CLOSED"]));
    assert_eq!(vars[0]["labels"], Value::Null);

    let mut t = harness(
        {
            let mut m = MockRepo::new();
            m.add_open("open", &[]);
            m
        },
        unscoped(),
    );
    t.list(json!({"include_closed": true}));
    assert_eq!(
        t.mock().issue_list_variables()[0]["states"],
        json!(["OPEN", "CLOSED"])
    );
}

/// An issue that closes between two pages of the single `[OPEN, CLOSED]`
/// connection is listed exactly once.
#[test]
fn issue_closing_between_pages_is_listed_once() {
    let mut m = MockRepo::new();
    let racer = m.add_open("racer", &[]); // 1 (page 1)
    for i in 0..149 {
        m.add_closed(&format!("c{i}"), Some("completed"), &[]);
    }
    let handle: Arc<OnceLock<Shared>> = Arc::new(OnceLock::new());
    let graphql = Arc::new(AtomicUsize::new(0));
    {
        let (handle, graphql) = (handle.clone(), graphql.clone());
        m.add_hook(move |method, path| {
            if method == "POST" && path == "/graphql" && graphql.fetch_add(1, Ordering::SeqCst) == 1
            {
                let mut m = lock(handle.get().unwrap());
                let i = m.issue_mut(racer);
                i.state = "closed".into();
                i.state_reason = Some("completed".into());
            }
        });
    }
    let mock = shared(m);
    handle.set(mock.clone()).ok().unwrap();
    let mut t = harness_shared(mock, unscoped());
    let got = t.list(json!({"include_closed": true}));
    assert_eq!(graphql.load(Ordering::SeqCst), 2, "two pages");
    let listed = ids(&got);
    assert_eq!(listed.len(), 150, "{listed:?}");
    assert_eq!(listed.iter().filter(|i| *i == "#1").count(), 1);
    assert_eq!(t.mock().issue(racer).state, "closed", "the race happened");
}

/// A node repeated on a later page: one ticket, the later copy's version,
/// and its child's relation resolved against that same version.
#[test]
fn repeated_node_keeps_the_later_read() {
    let mut m = MockRepo::new();
    let parent = m.add_node("parent", &["autobuild:icebox"]); // 1
    let child = m.add_open("child", &[]); // 2
    m.set_parent(child, parent);
    for i in 0..100 {
        m.add_closed(&format!("c{i}"), Some("completed"), &[]);
    }
    m.create_labels(&["later"]);
    m.issue_list_repeat = Some((
        parent,
        vec!["autobuild:icebox".into(), "node".into(), "later".into()],
    ));
    let mut t = harness(m, unscoped());
    let got = t.list(json!({"include_closed": true}));
    let listed = ids(&got);
    assert_eq!(listed.len(), 102, "{listed:?}");
    assert_eq!(listed.iter().filter(|i| *i == "#1").count(), 1);
    let tickets = got["tickets"].as_array().unwrap();
    let p = tickets.iter().find(|t| t["id"] == "#1").unwrap();
    assert_eq!(p["labels"], json!(["later"]), "the page-2 copy won");
    assert_eq!(p["status"], "icebox");
    assert_eq!(p["kind"], "node");
    let c = tickets.iter().find(|t| t["id"] == "#2").unwrap();
    assert_eq!(c["parent_id"], "#1");
    assert_eq!(t.mock().issue_list_graphql_calls(), 2);
}

// --- fallback ----------------------------------------------------------------

#[test]
fn schema_validation_errors_fall_back_to_rest() {
    for code in ["undefinedField", "argumentNotAccepted", "undefinedType"] {
        for (params, state) in [
            (json!({}), "open"),
            (json!({"status": "ready"}), "open"),
            (json!({"include_closed": true}), "all"),
            (json!({"status": "closed"}), "closed"),
            (json!({"status": "done"}), "closed"),
        ] {
            let mut want_t = harness(parity_repo(), unscoped());
            let want = want_t.list(params.clone());

            let mut m = parity_repo();
            m.queue_issue_list_reply(200, schema_error(code));
            let mut t = harness(m, unscoped());
            let got = t.list(params.clone());
            assert_eq!(got, want, "{code} {params}");
            assert_eq!(t.rest_listings(), [state], "{code} {params}");
            assert_eq!(t.mock().issue_list_graphql_calls(), 1);
        }
    }
}

/// Every failure other than a pure schema-validation error propagates:
/// no REST listing is attempted.
#[test]
fn other_failures_propagate_without_fallback() {
    let reset = (NOW + 30).to_string();
    let rl_headers = vec![
        ("x-ratelimit-remaining".to_string(), "0".to_string()),
        ("x-ratelimit-reset".to_string(), reset),
        ("x-ratelimit-resource".to_string(), "graphql".to_string()),
    ];
    let undefined = schema_error("undefinedField")["errors"][0].clone();
    let cases: Vec<(&str, MockReply, i64)> = vec![
        (
            "200 RATE_LIMITED",
            MockReply {
                status: 200,
                headers: rl_headers.clone(),
                body: json!({"data": null, "errors": [{"type": "RATE_LIMITED", "message": "API rate limit exceeded"}]}),
            },
            ERR_RATE_LIMITED,
        ),
        (
            "403 secondary",
            MockReply {
                status: 403,
                headers: vec![("retry-after".into(), "30".into())],
                body: json!({"message": "You have exceeded a secondary rate limit."}),
            },
            ERR_RATE_LIMITED,
        ),
        (
            "429",
            MockReply {
                status: 429,
                headers: vec![("retry-after".into(), "30".into())],
                body: json!({"message": "too many"}),
            },
            ERR_RATE_LIMITED,
        ),
        (
            "401",
            MockReply {
                status: 401,
                headers: Vec::new(),
                body: json!({"message": "Bad credentials"}),
            },
            ERR_AUTH_OR_PERMISSION,
        ),
        (
            "FORBIDDEN",
            MockReply {
                status: 200,
                headers: Vec::new(),
                body: json!({"data": null, "errors": [{"type": "FORBIDDEN", "message": "no"}]}),
            },
            ERR_UPSTREAM_ERROR,
        ),
        (
            "NOT_FOUND",
            MockReply {
                status: 200,
                headers: Vec::new(),
                body: json!({"data": {"repository": null}, "errors": [{"type": "NOT_FOUND", "path": ["repository"], "message": "Could not resolve to a Repository"}]}),
            },
            ERR_UPSTREAM_ERROR,
        ),
        (
            "INTERNAL",
            MockReply {
                status: 200,
                headers: Vec::new(),
                body: json!({"data": null, "errors": [{"type": "INTERNAL", "message": "Something went wrong"}]}),
            },
            ERR_UPSTREAM_ERROR,
        ),
        (
            "no type, no code",
            MockReply {
                status: 200,
                headers: Vec::new(),
                body: json!({"errors": [{"message": "Something went wrong"}]}),
            },
            ERR_UPSTREAM_ERROR,
        ),
        (
            "unknown code",
            MockReply {
                status: 200,
                headers: Vec::new(),
                body: json!({"errors": [{"extensions": {"code": "maxNodeLimitExceeded"}, "message": "too big"}]}),
            },
            ERR_UPSTREAM_ERROR,
        ),
        (
            "schema code with a type",
            MockReply {
                status: 200,
                headers: Vec::new(),
                body: json!({"errors": [{"type": "UNDEFINED_FIELD", "extensions": {"code": "undefinedField"}, "message": "x"}]}),
            },
            ERR_UPSTREAM_ERROR,
        ),
        (
            "schema + FORBIDDEN",
            MockReply {
                status: 200,
                headers: Vec::new(),
                body: json!({"errors": [undefined.clone(), {"type": "FORBIDDEN", "message": "no"}]}),
            },
            ERR_UPSTREAM_ERROR,
        ),
        (
            "schema with partial data",
            MockReply {
                status: 200,
                headers: Vec::new(),
                body: json!({"data": {"repository": {"issues": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": []}}}, "errors": [undefined.clone()]}),
            },
            ERR_UPSTREAM_ERROR,
        ),
        (
            "502",
            MockReply {
                status: 502,
                headers: Vec::new(),
                body: json!({"message": "Bad Gateway"}),
            },
            ERR_UPSTREAM_ERROR,
        ),
    ];
    for (name, r, want_code) in cases {
        let mut m = parity_repo();
        m.queue_issue_list_reply_with(r);
        let mut t = harness(m, unscoped());
        let (code, msg, data) = t.list_err(json!({"include_closed": true}));
        assert_eq!(code, want_code, "{name}: {msg}");
        if want_code == ERR_RATE_LIMITED {
            assert_eq!(data["retry_after_seconds"], 30, "{name}: {data}");
        }
        assert!(t.rest_listings().is_empty(), "{name}: no fallback");
        assert_eq!(t.mock().issue_list_graphql_calls(), 1, "{name}");
    }
}

/// A server without `Issue.blockedBy` rejects the query statically: REST
/// listing plus today's per-issue dependency reads (every hydrated open
/// issue, and closed ones whose summary counts blockers).
#[test]
fn missing_blocked_by_field_falls_back_to_rest_and_per_issue_reads() {
    let missing = json!({"errors": [{
        "path": ["query AbIssueList", "repository", "issues", "nodes", "blockedBy"],
        "extensions": {"code": "undefinedField", "typeName": "Issue", "fieldName": "blockedBy"},
        "locations": [{"line": 1, "column": 600}],
        "message": "Field 'blockedBy' doesn't exist on type 'Issue'",
    }]});
    let mut want_t = harness(parity_repo(), unscoped());
    let want = want_t.list(json!({"include_closed": true}));

    let mut m = parity_repo();
    m.queue_issue_list_reply(200, missing);
    let expected: BTreeSet<String> = m
        .issues
        .values()
        .filter(|i| !i.is_pr && (i.state == "open" || !i.blocked_by.is_empty()))
        .map(|i| deps_path(i.number))
        .collect();
    let mut t = harness(m, unscoped());
    let got = t.list(json!({"include_closed": true}));
    assert_eq!(got, want);
    assert_eq!(t.mock().issue_list_graphql_calls(), 1);
    assert_eq!(t.rest_listings(), ["all"]);
    let reads: BTreeSet<String> = t.dependency_reads().into_iter().collect();
    assert_eq!(reads, expected);
    assert_eq!(t.dependency_reads().len(), expected.len(), "once each");
}

// --- fatal relation reads ----------------------------------------------------

/// An auth or rate-limit failure in any relation read fails the whole
/// list (never a partial list); anything else omits only that issue.
#[test]
fn fatal_relation_reads_fail_the_whole_list() {
    let reset = (NOW + 30).to_string();
    type Headers = Vec<(String, String)>;
    let fatal: Vec<(&str, u16, Headers, i64)> = vec![
        ("401", 401, Vec::new(), ERR_AUTH_OR_PERMISSION),
        (
            "403 primary",
            403,
            vec![
                ("x-ratelimit-remaining".into(), "0".into()),
                ("x-ratelimit-reset".into(), reset.clone()),
            ],
            ERR_RATE_LIMITED,
        ),
        (
            "403 secondary",
            403,
            vec![("retry-after".into(), "30".into())],
            ERR_RATE_LIMITED,
        ),
        (
            "429",
            429,
            vec![("retry-after".into(), "30".into())],
            ERR_RATE_LIMITED,
        ),
    ];
    // #22: truncated connection; #23: a null blocker node.
    for target in [22u64, 23] {
        for (name, status, headers, want) in &fatal {
            let mut m = overflow_blockers_repo();
            m.force_with_headers("GET", &deps_path(target), 0, *status, headers.clone());
            m.forced.last_mut().unwrap().exact = true;
            let mut t = harness(m, unscoped());
            let (code, msg, data) = t.list_err(json!({"include_closed": true}));
            assert_eq!(code, *want, "#{target} {name}: {msg}");
            if *want == ERR_RATE_LIMITED {
                assert_eq!(data["retry_after_seconds"], 30, "#{target} {name}: {data}");
            }
            // Hydration runs in number order: #22's read precedes #23's,
            // and nothing is read after the failure.
            let reads = t.dependency_reads();
            assert_eq!(reads.last(), Some(&deps_path(target)), "#{target} {name}");
            assert_eq!(
                reads.len() as u64,
                target - 21,
                "#{target} {name}: {reads:?}"
            );
        }
    }

    // The schema-fallback path's per-issue read.
    let mut m = parity_repo();
    force_fallback(&mut m);
    m.force_exact("GET", &deps_path(16), 0, 401);
    let mut t = harness(m, unscoped());
    let (code, msg, _) = t.list_err(json!({}));
    assert_eq!(code, ERR_AUTH_OR_PERMISSION, "{msg}");
    assert_eq!(t.rest_listings(), ["open"]);

    // A scoped listing's out-of-scope parent lookup while the child's
    // blockers came inline.
    let mut m = MockRepo::new();
    let parent = m.add_node("out-of-scope parent", &[]); // 1
    let blocker = m.add_open("blocker", &[SCOPE]); // 2
    let child = m.add_open("child", &[SCOPE]); // 3
    m.set_parent(child, parent);
    m.add_blocker_edge(child, local(blocker));
    m.force_exact("GET", &format!("{REPO}/issues/{parent}"), 0, 401);
    let mut t = harness(m, scoped());
    let (code, msg, _) = t.list_err(json!({}));
    assert_eq!(code, ERR_AUTH_OR_PERMISSION, "{msg}");
    assert!(t.dependency_reads().is_empty(), "blockers were inline");
    assert!(t.mock().logged("GET /issues/1"));

    // Control: an ordinary failure omits only that issue.
    let mut m = overflow_blockers_repo();
    m.force_exact("GET", &deps_path(22), 0, 500);
    let mut t = harness(m, unscoped());
    let got = t.list(json!({"include_closed": true}));
    let listed = ids(&got);
    assert_eq!(listed.len(), 22, "{listed:?}");
    assert!(!listed.contains(&"#22".to_string()));
    assert!(listed.contains(&"#23".to_string()));
    let diags = got["diagnostics"].to_string();
    assert!(
        diags.contains("github #22: could not read relations: ") && diags.contains("omitted"),
        "{diags}"
    );
}

// --- fail-closed validation --------------------------------------------------

fn page(nodes: Vec<Value>, has_next: bool, cursor: Value) -> Value {
    json!({"data": {"repository": {"issues": {
        "pageInfo": {"hasNextPage": has_next, "endCursor": cursor},
        "nodes": nodes,
    }}}})
}

/// A valid node for issue `n` of `m`, edited by `f`.
fn node_with(m: &MockRepo, n: u64, f: impl FnOnce(&mut Value)) -> Value {
    let mut v = m.issue_graphql_node(m.issue(n));
    f(&mut v);
    v
}

/// A valid `blockedBy` node for local issue #1.
fn blocker_node() -> Value {
    json!({
        "number": 1, "databaseId": 1001, "state": "CLOSED", "stateReason": "COMPLETED",
        "url": "https://github.com/octo/widgets/issues/1",
        "repository": {"nameWithOwner": "octo/widgets"},
    })
}

#[test]
fn malformed_responses_are_errors_never_partial_lists() {
    let base = || {
        let mut m = MockRepo::new();
        m.add_closed("a", Some("completed"), &["bug"]); // 1
        m.add_closed("b", Some("completed"), &[]); // 2
        m
    };
    let m = base();
    let ok1 = node_with(&m, 1, |_| {});
    let bad_node =
        |f: fn(&mut Value)| page(vec![ok1.clone(), node_with(&m, 2, f)], false, json!("c:2"));
    let cases: Vec<(&str, Vec<Value>, &str)> = vec![
        (
            "repository null without errors",
            vec![json!({"data": {"repository": null}})],
            "no repository",
        ),
        (
            "no repository key",
            vec![json!({"data": {}})],
            "no repository",
        ),
        (
            "issues missing",
            vec![json!({"data": {"repository": {}}})],
            "`repository.issues`",
        ),
        (
            "pageInfo missing",
            vec![json!({"data": {"repository": {"issues": {"nodes": []}}}})],
            "`pageInfo`",
        ),
        (
            "hasNextPage not a bool",
            vec![
                json!({"data": {"repository": {"issues": {"pageInfo": {"hasNextPage": "yes", "endCursor": null}, "nodes": []}}}}),
            ],
            "`pageInfo.hasNextPage`",
        ),
        (
            "nodes missing",
            vec![
                json!({"data": {"repository": {"issues": {"pageInfo": {"hasNextPage": false, "endCursor": null}}}}}),
            ],
            "`nodes`",
        ),
        (
            "nodes not an array",
            vec![
                json!({"data": {"repository": {"issues": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": {}}}}}),
            ],
            "`nodes`",
        ),
        (
            "hasNextPage with null cursor",
            vec![page(vec![ok1.clone()], true, Value::Null)],
            "did not advance",
        ),
        (
            "hasNextPage with empty cursor",
            vec![page(vec![ok1.clone()], true, json!(""))],
            "did not advance",
        ),
        (
            "repeating cursor",
            vec![
                page(vec![ok1.clone()], true, json!("c:1")),
                page(vec![], true, json!("c:1")),
            ],
            "did not advance",
        ),
        (
            "null node",
            vec![page(vec![ok1.clone(), Value::Null], false, json!("c:2"))],
            "a null issue node",
        ),
        (
            "no number",
            vec![bad_node(|v| {
                v.as_object_mut().unwrap().remove("number");
            })],
            "no valid `number`",
        ),
        (
            "no databaseId",
            vec![bad_node(|v| {
                v.as_object_mut().unwrap().remove("databaseId");
            })],
            "#2: `databaseId`",
        ),
        (
            "null databaseId",
            vec![bad_node(|v| v["databaseId"] = Value::Null)],
            "#2: `databaseId`",
        ),
        (
            "state missing",
            vec![bad_node(|v| {
                v.as_object_mut().unwrap().remove("state");
            })],
            "#2: `state`",
        ),
        (
            "title not a string",
            vec![bad_node(|v| v["title"] = json!(7))],
            "#2: `title`",
        ),
        (
            "stateReason wrong type",
            vec![bad_node(|v| v["stateReason"] = json!(1))],
            "#2: `stateReason`",
        ),
        (
            "createdAt missing",
            vec![bad_node(|v| {
                v.as_object_mut().unwrap().remove("createdAt");
            })],
            "#2: `createdAt`",
        ),
        (
            "url missing",
            vec![bad_node(|v| {
                v.as_object_mut().unwrap().remove("url");
            })],
            "#2: `url`",
        ),
        (
            "repository missing",
            vec![bad_node(|v| {
                v.as_object_mut().unwrap().remove("repository");
            })],
            "#2: `repository`",
        ),
        (
            "bad nameWithOwner",
            vec![bad_node(|v| {
                v["repository"]["nameWithOwner"] = json!("widgets")
            })],
            "#2: `repository.nameWithOwner`",
        ),
        (
            "labels missing",
            vec![bad_node(|v| {
                v.as_object_mut().unwrap().remove("labels");
            })],
            "#2: `labels`",
        ),
        (
            "labels null",
            vec![bad_node(|v| v["labels"] = Value::Null)],
            "#2: `labels`",
        ),
        (
            "labels totalCount missing",
            vec![bad_node(|v| {
                v["labels"].as_object_mut().unwrap().remove("totalCount");
            })],
            "#2: `labels`: `totalCount`",
        ),
        (
            "labels totalCount wrong type",
            vec![bad_node(|v| v["labels"]["totalCount"] = json!("1"))],
            "#2: `labels`: `totalCount`",
        ),
        (
            "labels nodes missing",
            vec![bad_node(|v| {
                v["labels"].as_object_mut().unwrap().remove("nodes");
            })],
            "#2: `labels.nodes`",
        ),
        (
            "labels nodes not an array",
            vec![bad_node(|v| v["labels"]["nodes"] = json!({}))],
            "#2: `labels.nodes`",
        ),
        (
            "label without name",
            vec![bad_node(|v| {
                v["labels"] = json!({"totalCount": 1, "nodes": [{}]})
            })],
            "#2: `labels.nodes[]`",
        ),
        (
            "totalCount below nodes",
            vec![bad_node(|v| {
                v["labels"] = json!({"totalCount": 0, "nodes": [{"name": "x"}]})
            })],
            "#2: `labels.totalCount`",
        ),
        (
            "assignees totalCount missing",
            vec![bad_node(|v| {
                v["assignees"].as_object_mut().unwrap().remove("totalCount");
            })],
            "#2: `assignees`: `totalCount`",
        ),
        (
            "assignees nodes wrong type",
            vec![bad_node(|v| v["assignees"]["nodes"] = json!("octocat"))],
            "#2: `assignees.nodes`",
        ),
        (
            "parent wrong type",
            vec![bad_node(|v| v["parent"] = json!(5))],
            "#2: `parent`",
        ),
        (
            "parent without repository",
            vec![bad_node(|v| v["parent"] = json!({"number": 1}))],
            "#2: `parent`: `repository`",
        ),
        (
            "parent missing",
            vec![bad_node(|v| {
                v.as_object_mut().unwrap().remove("parent");
            })],
            "#2: `parent`",
        ),
        (
            "subIssuesSummary missing",
            vec![bad_node(|v| {
                v.as_object_mut().unwrap().remove("subIssuesSummary");
            })],
            "#2: `subIssuesSummary`",
        ),
        (
            "subIssuesSummary total wrong type",
            vec![bad_node(|v| v["subIssuesSummary"]["total"] = json!(null))],
            "#2: `subIssuesSummary`: `total`",
        ),
        (
            "dependencies missing",
            vec![bad_node(|v| {
                v.as_object_mut()
                    .unwrap()
                    .remove("issueDependenciesSummary");
            })],
            "#2: `issueDependenciesSummary`",
        ),
        (
            "blockedBy missing",
            vec![bad_node(|v| {
                v["issueDependenciesSummary"]
                    .as_object_mut()
                    .unwrap()
                    .remove("blockedBy");
            })],
            "#2: `issueDependenciesSummary`: `blockedBy`",
        ),
        (
            "blockedBy connection missing",
            vec![bad_node(|v| {
                v.as_object_mut().unwrap().remove("blockedBy");
            })],
            "#2: `blockedBy` is missing",
        ),
        (
            "blockedBy connection not an object",
            vec![bad_node(|v| v["blockedBy"] = json!([]))],
            "#2: `blockedBy` is missing or not an object",
        ),
        (
            "blockedBy totalCount missing",
            vec![bad_node(|v| v["blockedBy"] = json!({"nodes": []}))],
            "#2: `blockedBy`: `totalCount`",
        ),
        (
            "blockedBy totalCount below nodes",
            vec![bad_node(|v| {
                v["blockedBy"] = json!({"totalCount": 0, "nodes": [blocker_node()]})
            })],
            "#2: `blockedBy.totalCount` (0)",
        ),
        (
            "blocker without repository",
            vec![bad_node(|v| {
                let mut b = blocker_node();
                b.as_object_mut().unwrap().remove("repository");
                v["blockedBy"] = json!({"totalCount": 1, "nodes": [b]})
            })],
            "#2: `blockedBy.nodes[]`: blocker #1: `repository`",
        ),
        (
            "blocker bad nameWithOwner",
            vec![bad_node(|v| {
                let mut b = blocker_node();
                b["repository"]["nameWithOwner"] = json!("widgets");
                v["blockedBy"] = json!({"totalCount": 1, "nodes": [b]})
            })],
            "#2: `blockedBy.nodes[]`: blocker #1: `repository.nameWithOwner`",
        ),
        (
            "blocker number 0",
            vec![bad_node(|v| {
                let mut b = blocker_node();
                b["number"] = json!(0);
                v["blockedBy"] = json!({"totalCount": 1, "nodes": [b]})
            })],
            "#2: `blockedBy.nodes[]`: a blocker has no valid `number`",
        ),
        (
            "blocker stateReason wrong type",
            vec![bad_node(|v| {
                let mut b = blocker_node();
                b["stateReason"] = json!(5);
                v["blockedBy"] = json!({"totalCount": 1, "nodes": [b]})
            })],
            "#2: `blockedBy.nodes[]`: blocker #1: `stateReason`",
        ),
    ];
    for (name, replies, needle) in cases {
        let mut m = base();
        for r in replies {
            m.queue_issue_list_reply(200, r);
        }
        let mut t = harness(m, unscoped());
        let (code, msg, _) = t.list_err(json!({"include_closed": true}));
        assert_eq!(code, ERR_UPSTREAM_ERROR, "{name}: {msg}");
        assert!(
            msg.contains("unexpected GitHub GraphQL issue listing for octo/widgets"),
            "{name}: {msg}"
        );
        assert!(msg.contains(needle), "{name}: {msg:?} lacks {needle:?}");
        assert!(t.rest_listings().is_empty(), "{name}: no fallback");
    }
}

#[test]
fn more_than_max_pages_is_an_error() {
    let mut m = MockRepo::new();
    m.add_closed("a", Some("completed"), &[]);
    m.issue_list_endless = true;
    let mut t = harness(m, unscoped());
    let (code, msg, _) = t.list_err(json!({"status": "done"}));
    assert_eq!(code, ERR_UPSTREAM_ERROR, "{msg}");
    assert!(msg.contains("more than 10000 issues"), "{msg}");
    assert_eq!(t.mock().issue_list_graphql_calls(), ab_github::MAX_PAGES);
    assert!(t.rest_listings().is_empty());
}
