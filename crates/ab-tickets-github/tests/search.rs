//! `ticket.search` (tickets.md §5.7): in-process server tests over the
//! stateful mock, whose `/search/issues` returns items in descending issue
//! number order so rank restoration is observable.

mod support;

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use ab_github::EnvSource;
use ab_github::testing::{FakeCommandRunner, ManualClock};
use ab_ticket_protocol::{
    ERR_INVALID_INPUT, ERR_RATE_LIMITED, ERR_UPSTREAM_ERROR, MAX_SEARCH_LIMIT,
};
use ab_tickets_github::search::{INCOMPLETE_DIAGNOSTIC, RATE_LIMIT_CONTEXT};
use ab_tickets_github::{Deps, Session};
use serde_json::{Value, json};
use support::mock_github::{Ev, MockRepo, Shared, fake_transport, lock, shared};

const SCOPE: &str = "ab-managed";
const READY: &str = "autobuild:ready";
const NOW: u64 = 1_700_000_000;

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

struct T {
    session: Session,
    mock: Shared,
    next_id: i64,
    init: Value,
}

fn harness(mock: MockRepo, config: Value) -> T {
    let mut config = config;
    if config.get("adapter").is_none() {
        config["adapter"] = json!({"repo": "octo/widgets"});
    }
    let mock = shared(mock);
    let deps = Deps {
        env: env(),
        runner: runner(),
        clock: Arc::new(ManualClock::at_epoch_secs(NOW)),
        transport: fake_transport(mock.clone()),
        on_fatal: Arc::new(|_| {}),
    };
    let mut t = T {
        session: Session::new(deps),
        mock,
        next_id: 1,
        init: Value::Null,
    };
    t.init = t.ok(
        "initialize",
        json!({
            "protocol_version": 1,
            "repo_root": "/nonexistent/repo",
            "base_branch": "main",
            "config": config,
        }),
    );
    t
}

fn unscoped(mock: MockRepo) -> T {
    harness(mock, json!({}))
}

impl T {
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        serde_json::from_str(
            &self
                .session
                .handle_line(line.to_string().as_bytes())
                .expect("a response"),
        )
        .unwrap()
    }

    #[track_caller]
    fn ok(&mut self, method: &str, params: Value) -> Value {
        let resp = self.call(method, params);
        assert!(resp.get("error").is_none(), "{method}: {resp}");
        resp["result"].clone()
    }

    #[track_caller]
    fn search(&mut self, params: Value) -> Value {
        self.ok("ticket.search", params)
    }

    /// The error `(code, message, data)`.
    #[track_caller]
    fn search_err(&mut self, params: Value) -> (i64, String, Value) {
        let resp = self.call("ticket.search", params);
        assert!(resp.get("result").is_none(), "{resp}");
        let e = &resp["error"];
        (
            e["code"].as_i64().unwrap(),
            e["message"].as_str().unwrap().to_string(),
            e["data"].clone(),
        )
    }

    fn mock(&self) -> std::sync::MutexGuard<'_, MockRepo> {
        lock(&self.mock)
    }

    fn searches(&self) -> Vec<(String, u32)> {
        self.mock().search_requests()
    }

    /// The last search request's `(q, per_page)`.
    fn last_search(&self) -> (String, u32) {
        self.searches().pop().expect("a search request")
    }
}

fn ids(r: &Value) -> Vec<String> {
    r["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_string())
        .collect()
}

fn diags(r: &Value) -> Vec<String> {
    r["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d.as_str().unwrap().to_string())
        .collect()
}

/// Whether any logged request touched issue `n` (detail, PATCH, timeline
/// GraphQL aside, relations).
fn touched(mock: &MockRepo, n: u64) -> bool {
    let exact = format!("/issues/{n}");
    let nested = format!("/issues/{n}/");
    mock.log
        .iter()
        .any(|l| l.path.ends_with(&exact) || l.path.contains(&nested))
}

/// A forced `/search/issues` reply carrying `items`.
fn force_items(mock: &mut MockRepo, items: Vec<Value>, incomplete: bool) {
    let total = items.len();
    mock.force_reply(
        "GET",
        "/search/issues",
        0,
        200,
        Vec::new(),
        json!({"total_count": total, "incomplete_results": incomplete, "items": items}),
    );
}

// --- 1. capability -----------------------------------------------------------

#[test]
fn initialize_advertises_search() {
    let t = unscoped(MockRepo::new());
    assert_eq!(t.init["capabilities"]["search"], json!(true), "{}", t.init);
}

// --- 2. rank order -----------------------------------------------------------

#[test]
fn results_keep_search_rank_not_issue_number_order() {
    let mut m = MockRepo::new();
    m.add_open("alpha one", &[]); // #1
    m.add_open("alpha two", &[]); // #2
    m.add_open("beta three", &[]); // #3
    let mut t = unscoped(m);
    let r = t.search(json!({"query": "alpha"}));
    assert_eq!(ids(&r), vec!["#2", "#1"], "{r}");
    assert_eq!(r["tickets"][0]["title"], "alpha two");
    assert_eq!(r["tickets"][0]["status"], "triage");
    let (q, per_page) = t.last_search();
    assert_eq!(q, "is:issue repo:octo/widgets alpha");
    assert_eq!(per_page, 30, "the default limit");

    // A forced rank that is neither ascending nor descending survives the
    // PR being filtered out.
    let mut m = MockRepo::new();
    for title in ["a", "b"] {
        m.add_open(title, &[]); // #1, #2
    }
    m.add_pr("pr"); // #3
    m.add_open("d", &[]); // #4
    m.add_open("e", &[]); // #5
    let items = [5, 3, 4].map(|n| m.issue_value(n)).to_vec();
    force_items(&mut m, items, false);
    let mut t = unscoped(m);
    let r = t.search(json!({"query": "anything"}));
    assert_eq!(ids(&r), vec!["#5", "#4"], "{r}");
    assert!(
        !touched(&t.mock(), 3),
        "the PR is dropped before projection"
    );
}

// --- 3. B1: stale reopened labels heal to triage -----------------------------

/// A reopened issue labelled ready before the reopen (Stale) and one
/// re-labelled after it (Fresh), both matching `alpha`.
fn reopen_pair() -> MockRepo {
    let mut m = MockRepo::new();
    m.add_issue_with(
        "alpha stale",
        "open",
        Some("reopened"),
        &[READY],
        vec![Ev::Labeled(READY.into()), Ev::Reopened],
    ); // #1
    m.add_issue_with(
        "alpha fresh",
        "open",
        Some("reopened"),
        &[READY],
        vec![Ev::Reopened, Ev::Labeled(READY.into())],
    ); // #2
    m
}

#[test]
fn triage_search_heals_a_stale_reopened_label_and_excludes_fresh() {
    let mut t = unscoped(reopen_pair());
    let r = t.search(json!({"query": "alpha", "status": "triage"}));
    assert_eq!(ids(&r), vec!["#1"], "{r}");
    assert_eq!(r["tickets"][0]["status"], "triage");
    assert!(
        !r["tickets"][0]["labels"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l == READY),
        "{r}"
    );
    let (q, per_page) = t.last_search();
    assert!(q.contains("is:open"), "{q}");
    assert!(!q.contains("-label:"), "{q}");
    assert_eq!(per_page, MAX_SEARCH_LIMIT, "triage over-fetches");
    let m = t.mock();
    let patches = m.requests("PATCH", "/issues/1");
    assert_eq!(patches.len(), 1, "the heal");
    assert_eq!(patches[0].body.as_ref().unwrap()["labels"], json!([]));
    assert!(m.issue(1).labels.is_empty(), "the stale label was removed");
    assert!(
        m.requests("PATCH", "/issues/2").is_empty(),
        "Fresh is not healed"
    );
    assert_eq!(m.issue(2).labels, vec![READY.to_string()]);
}

#[test]
fn fresh_reopened_issue_is_found_as_ready() {
    let mut t = unscoped(reopen_pair());
    let r = t.search(json!({"query": "alpha fresh", "status": "ready"}));
    assert_eq!(ids(&r), vec!["#2"], "{r}");
    assert_eq!(r["tickets"][0]["status"], "ready");
    let (q, _) = t.last_search();
    assert!(q.contains("is:open label:\"autobuild:ready\""), "{q}");
}

// --- 4. scope ----------------------------------------------------------------

#[test]
fn scoped_search_qualifies_and_filters_a_widened_response_before_projection() {
    let mut m = MockRepo::new();
    m.add_open("match in scope", &[SCOPE]); // #1
    // Reopened + stale-looking: reaching projection would read the timeline.
    m.add_issue_with(
        "match out of scope",
        "open",
        Some("reopened"),
        &[READY],
        vec![Ev::Labeled(READY.into()), Ev::Reopened],
    ); // #2
    m.add_issue_with(
        "match foreign",
        "open",
        Some("reopened"),
        &[SCOPE, READY],
        vec![Ev::Labeled(READY.into()), Ev::Reopened],
    ); // #3
    m.add_pr("match pr"); // #4
    m.issue_mut(4).labels.push(SCOPE.into());

    // Unforced: the qualifier is sent and the mock's own filter applies.
    let mut t = harness(m, json!({"scope_label": SCOPE}));
    let r = t.search(json!({"query": "match in"}));
    assert_eq!(ids(&r), vec!["#1"], "{r}");
    let (q, _) = t.last_search();
    assert_eq!(
        q,
        "is:issue repo:octo/widgets label:\"ab-managed\" match in"
    );
    assert!(
        !r["tickets"][0]["labels"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l == SCOPE),
        "the scope label is hidden like on list: {r}"
    );

    // Forced: GitHub ignores every qualifier.
    {
        let mut m = t.mock();
        let mut foreign = m.issue_value(3);
        foreign["repository_url"] = json!("https://api.github.com/repos/evil/other");
        let items = vec![
            m.issue_value(2),
            foreign,
            m.issue_value(4),
            m.issue_value(1),
        ];
        force_items(&mut m, items, false);
        m.log.clear();
    }
    let r = t.search(json!({"query": "match"}));
    assert_eq!(ids(&r), vec!["#1"], "{r}");
    let m = t.mock();
    for n in [2, 3, 4] {
        assert!(!touched(&m, n), "#{n} reached projection: {:#?}", m.log);
    }
    assert_eq!(m.timeline_graphql_calls(), 0, "no reopen timeline reads");
    assert!(m.writes().is_empty(), "no heal writes");
}

// --- 5. status ---------------------------------------------------------------

#[test]
fn status_filters_use_superset_prefilters_and_canonical_post_filters() {
    let mut m = MockRepo::new();
    m.add_open("alpha triage", &[]); // #1
    m.add_open("alpha ice", &["autobuild:icebox"]); // #2
    m.add_open("alpha ready", &[READY]); // #3
    m.add_open("alpha doing", &["autobuild:in-progress"]); // #4
    m.add_closed("alpha done", Some("completed"), &[]); // #5
    m.add_closed("alpha dropped", Some("not_planned"), &[]); // #6
    let mut t = unscoped(m);

    let cases: [(&str, &str, &str, u32); 6] = [
        ("triage", "#1", "is:open alpha", 100),
        (
            "icebox",
            "#2",
            "is:open label:\"autobuild:icebox\" alpha",
            30,
        ),
        ("ready", "#3", "is:open label:\"autobuild:ready\" alpha", 30),
        (
            "in_progress",
            "#4",
            "is:open label:\"autobuild:in-progress\" alpha",
            30,
        ),
        ("done", "#5", "is:closed alpha", 100),
        ("closed", "#6", "is:closed alpha", 100),
    ];
    for (status, id, suffix, per_page) in cases {
        let r = t.search(json!({"query": "alpha", "status": status}));
        assert_eq!(ids(&r), vec![id], "{status}: {r}");
        assert_eq!(r["tickets"][0]["status"], status);
        let (q, pp) = t.last_search();
        assert_eq!(
            q,
            format!("is:issue repo:octo/widgets {suffix}"),
            "{status}"
        );
        assert_eq!(pp, per_page, "{status}");
    }

    // No status: every state, including closed ones.
    let r = t.search(json!({"query": "alpha"}));
    assert_eq!(ids(&r), vec!["#6", "#5", "#4", "#3", "#2", "#1"], "{r}");
    assert_eq!(t.last_search().0, "is:issue repo:octo/widgets alpha");

    let (code, msg, _) = t.search_err(json!({"query": "alpha", "status": "doing"}));
    assert_eq!(code, ERR_INVALID_INPUT, "{msg}");
}

// --- 6. limit ----------------------------------------------------------------

#[test]
fn limit_is_honoured_and_clamped() {
    let mut m = MockRepo::new();
    for title in ["alpha 1", "alpha 2", "alpha 3"] {
        m.add_open(title, &[]);
    }
    let mut t = unscoped(m);
    let r = t.search(json!({"query": "alpha", "limit": 2}));
    assert_eq!(ids(&r), vec!["#3", "#2"], "{r}");
    assert_eq!(t.last_search().1, 2, "no over-fetch");

    let r = t.search(json!({"query": "alpha", "limit": 500}));
    assert_eq!(ids(&r).len(), 3);
    assert_eq!(t.last_search().1, MAX_SEARCH_LIMIT, "clamped");

    let r = t.search(json!({"query": "alpha", "limit": 0}));
    assert_eq!(ids(&r), vec!["#3"], "clamped up to 1: {r}");
    assert_eq!(t.last_search().1, 1);

    let r = t.search(json!({"query": "alpha", "status": "triage", "limit": 2}));
    assert_eq!(ids(&r), vec!["#3", "#2"], "{r}");
    assert_eq!(t.last_search().1, MAX_SEARCH_LIMIT, "triage over-fetches");
}

// --- 7. rate limits ----------------------------------------------------------

#[test]
fn rate_limits_keep_code_and_retry_after_with_search_context() {
    let cases: [(u16, Vec<(String, String)>); 2] = [
        (
            403,
            vec![
                ("x-ratelimit-remaining".into(), "0".into()),
                ("x-ratelimit-resource".into(), "search".into()),
                ("x-ratelimit-reset".into(), (NOW + 30).to_string()),
            ],
        ),
        (429, vec![("retry-after".into(), "30".into())]),
    ];
    for (status, headers) in cases {
        let mut m = MockRepo::new();
        m.add_open("alpha", &[]);
        m.force_with_headers("GET", "/search/issues", 0, status, headers);
        let mut t = unscoped(m);
        let (code, msg, data) = t.search_err(json!({"query": "alpha"}));
        assert_eq!(code, ERR_RATE_LIMITED, "{status}: {msg}");
        assert!(msg.starts_with(RATE_LIMIT_CONTEXT), "{status}: {msg}");
        assert!(
            msg.contains("GitHub issue search is rate limited (30 requests/minute)"),
            "{msg}"
        );
        assert_eq!(data["retry_after_seconds"], 30, "{status}: {data}");
    }
}

#[test]
fn other_errors_keep_their_code_without_rate_limit_context() {
    for (status, code) in [(500, ERR_UPSTREAM_ERROR), (422, ERR_INVALID_INPUT)] {
        let mut m = MockRepo::new();
        m.force("GET", "/search/issues", 0, status);
        let mut t = unscoped(m);
        let (c, msg, _) = t.search_err(json!({"query": "alpha"}));
        assert_eq!(c, code, "{status}: {msg}");
        assert!(!msg.contains("rate limited"), "{status}: {msg}");
    }
}

// --- 8. incomplete results ---------------------------------------------------

#[test]
fn incomplete_results_add_a_diagnostic() {
    let mut m = MockRepo::new();
    m.add_open("alpha", &[]);
    let items = vec![m.issue_value(1)];
    force_items(&mut m, items, true);
    let mut t = unscoped(m);
    let r = t.search(json!({"query": "alpha"}));
    assert_eq!(ids(&r), vec!["#1"]);
    assert_eq!(diags(&r), vec![INCOMPLETE_DIAGNOSTIC.to_string()]);

    let mut m = MockRepo::new();
    m.add_open("alpha", &[]);
    let mut t = unscoped(m);
    assert!(diags(&t.search(json!({"query": "alpha"}))).is_empty());
}

// --- 9. refusals without HTTP ------------------------------------------------

#[test]
fn widening_qualifiers_and_config_errors_refuse_without_http() {
    let mut t = unscoped(MockRepo::new());
    for query in ["x repo:evil/other", "-ORG:evil x", "user:someone", "   "] {
        let (code, msg, _) = t.search_err(json!({"query": query}));
        assert_eq!(code, ERR_INVALID_INPUT, "{query:?}: {msg}");
    }
    assert!(t.mock().log.is_empty(), "{:#?}", t.mock().log);

    let mut t = harness(
        MockRepo::new(),
        json!({"adapter": {"repo": "octo/widgets", "state_labels": {"done": "finished"}}}),
    );
    let (code, msg, _) = t.search_err(json!({"query": "alpha"}));
    assert_eq!(code, ERR_INVALID_INPUT, "{msg}");
    assert!(msg.contains("configuration is invalid"), "{msg}");
    assert!(t.mock().log.is_empty());
}
