//! Watch engine tests: `apply_tracked` + `poll_cycle` driven directly (no
//! threads) over the real `WatchShared` and a `ManualClock`.

#[path = "../../../tests/support/mock_forge.rs"]
mod mock_forge;

use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ab_forge_protocol::TrackedBuild;
use ab_github::testing::{FakeCommandRunner, FakeGitHubTransport, ManualClock};
use ab_github::{EnvSource, GitHubClient, RepoSlug};
use serde_json::{Value, json};

use super::*;
use crate::server::Output;
use crate::watch::shared::{StartInfo, WatchShared};
use mock_forge::*;

const T0: u64 = 1_700_000_000;
const INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct H {
    mock: Arc<MockForge>,
    clock: Arc<ManualClock>,
    shared: Arc<WatchShared>,
    sink: Sink,
    cursor: usize,
    watcher: Watcher,
    info: StartInfo,
}

pub fn tb(id: &str, branch: &str, pr: Option<u64>) -> TrackedBuild {
    TrackedBuild {
        build_id: id.into(),
        slug: id.into(),
        branch: branch.into(),
        target_branch: "main".into(),
        pr_number: pr,
        pr_url: pr.map(|n| format!("https://github.com/o/r/pull/{n}")),
    }
}

fn harness(mock: MockForge, tracked: Vec<TrackedBuild>) -> H {
    let mock = Arc::new(mock);
    let mut env = HashMap::new();
    env.insert("GITHUB_TOKEN".to_string(), "t".to_string());
    let env: Arc<dyn EnvSource> = Arc::new(env);
    let transport = Arc::new(FakeGitHubTransport::new());
    let m = mock.clone();
    transport.respond_with(move |req| m.handle(req));
    let clock = Arc::new(ManualClock::at_epoch_secs(T0));
    let client = GitHubClient::from_env(
        env,
        Arc::new(FakeCommandRunner::new()),
        clock.clone(),
        transport,
    )
    .build()
    .unwrap();
    let sink = Sink::default();
    let shared = Arc::new(WatchShared::new(Arc::new(Output::new(Box::new(
        sink.clone(),
    )))));
    let info = shared.start(tracked, b"{\"start\":true}\n").unwrap();
    let ctx = WatchCtx {
        client: Arc::new(client),
        slug: "o/r".parse::<RepoSlug>().unwrap(),
        clock: clock.clone(),
    };
    let watcher = Watcher::new(Ok(ctx), info.token.clone(), INTERVAL, info.initial.clone());
    H {
        mock,
        clock,
        shared,
        sink,
        cursor: 0,
        watcher,
        info,
    }
}

impl H {
    fn cycle(&mut self) -> CycleOutcome {
        let (snap, _) = self.shared.snapshot(&self.info.token).expect("active");
        self.watcher.apply_tracked(snap);
        self.watcher.poll_cycle(self.shared.as_ref())
    }

    fn cycle_with(&mut self, publ: &dyn Publisher) -> CycleOutcome {
        let (snap, _) = self.shared.snapshot(&self.info.token).expect("active");
        self.watcher.apply_tracked(snap);
        self.watcher.poll_cycle(publ)
    }

    /// Notification lines written since the last call.
    fn events(&mut self) -> Vec<Value> {
        let buf = self.sink.0.lock().unwrap().clone();
        let text = String::from_utf8(buf[self.cursor..].to_vec()).unwrap();
        self.cursor = buf.len();
        text.lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|v| v.get("method").is_some())
            .collect()
    }

    fn set_tracked(&self, tracked: Vec<TrackedBuild>) {
        self.shared
            .set_tracked(tracked, |_| b"{\"ack\":true}\n".to_vec())
            .unwrap();
    }

    fn requests(&self) -> usize {
        self.mock.log().len()
    }
}

fn methods(ev: &[Value]) -> Vec<String> {
    ev.iter()
        .map(|e| {
            let m = e["method"]
                .as_str()
                .unwrap()
                .trim_start_matches("event.")
                .to_owned();
            match m.as_str() {
                "diagnostic" => format!("diagnostic:{}", e["params"]["code"].as_str().unwrap()),
                "ci_status" => format!("ci_status:{}", e["params"]["state"].as_str().unwrap()),
                _ => m,
            }
        })
        .collect()
}

fn changes(ev: &Value) -> Vec<String> {
    serde_json::from_value(ev["params"]["changes"].clone()).unwrap()
}

/// PR 1 on `ab/b` at `h1`, no CI, no reviews.
fn one_pr() -> MockForge {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    m
}

#[test]
fn empty_tracked_makes_zero_requests() {
    let mut h = harness(MockForge::new(), vec![]);
    for _ in 0..3 {
        let out = h.cycle();
        assert_eq!(out.next_delay, INTERVAL);
    }
    h.set_tracked(vec![]);
    h.cycle();
    assert_eq!(h.requests(), 0);
    assert!(h.events().is_empty());
}

#[test]
fn etag_304_second_cycle_is_conditional_and_silent() {
    let m = one_pr();
    m.state().checks.insert(
        "h1".into(),
        vec![vec![check_run(1, "ci", "completed", Some("success"))]],
    );
    m.state()
        .reviews
        .insert(1, vec![review(5, "APPROVED", "lgtm", "alice", "t1")]);
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    let ev = h.events();
    assert_eq!(methods(&ev), vec!["pr_updated", "ci_status:passed"]);
    assert_eq!(changes(&ev[0]), vec!["discovered"]);
    let first = h.requests();
    assert_eq!(first, 6, "pull + 2 CI + 3 lists");
    h.mock.clear_log();
    h.cycle();
    assert!(h.events().is_empty());
    let log = h.mock.log();
    assert_eq!(log.len(), 6);
    assert!(log.iter().all(|e| e.if_none_match.is_some()), "{log:?}");
}

#[test]
fn multi_page_ci_end_to_end() {
    let m = one_pr();
    m.state().checks.insert(
        "h1".into(),
        vec![
            vec![check_run(1, "a", "completed", Some("success"))],
            vec![check_run(2, "b", "completed", Some("success"))],
        ],
    );
    m.state().statuses.insert(
        "h1".into(),
        vec![
            vec![json!({"id": 1, "context": "s1", "state": "success", "updated_at": "t1"})],
            vec![json!({"id": 2, "context": "s2", "state": "success", "updated_at": "t1"})],
        ],
    );
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    assert_eq!(methods(&h.events()), vec!["pr_updated", "ci_status:passed"]);
    // Page 2 of the check runs now fails; the other pages stay 304.
    h.mock.state().checks.get_mut("h1").unwrap()[1] =
        vec![check_run(2, "b", "completed", Some("failure"))];
    h.mock.clear_log();
    h.cycle();
    let ev = h.events();
    assert_eq!(methods(&ev), vec!["ci_status:failed"]);
    assert_eq!(ev[0]["params"]["failed_checks"][0]["name"], "b");
    assert_eq!(
        ev[0]["params"]["failed_checks"][0]["url"],
        "https://ci.example/run/2"
    );
    assert_eq!(ev[0]["params"]["summary"], "4 checks: 3 passed, 1 failed");
    let ci: Vec<_> = h
        .mock
        .log()
        .into_iter()
        .filter(|e| e.path.contains("/commits/"))
        .collect();
    assert_eq!(ci.len(), 4);
    assert!(ci.iter().all(|e| e.if_none_match.is_some()));
}

#[test]
fn ci_never_reports_from_a_partial_result() {
    // Check runs OK but statuses 500 → no ci_status.
    let m = one_pr();
    m.state().checks.insert(
        "h1".into(),
        vec![vec![check_run(1, "a", "completed", Some("success"))]],
    );
    m.inject("/status", json_resp(500, json!({"message": "boom"})));
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    assert_eq!(methods(&h.events()), vec!["pr_updated"]);
    assert_eq!(h.watcher.build("b").unwrap().state.ci_emitted, None);
    h.cycle();
    assert_eq!(methods(&h.events()), vec!["ci_status:passed"]);

    // Malformed check runs → one ci_unavailable warning, no event.
    let m = one_pr();
    for _ in 0..2 {
        m.inject("/check-runs", json_resp(200, json!({"total_count": 1})));
    }
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    assert_eq!(
        methods(&h.events()),
        vec!["pr_updated", "diagnostic:ci_unavailable"]
    );
    h.cycle();
    assert!(h.events().is_empty(), "deduplicated");

    // Page cap with every fetched check passing → no `passed`.
    let m = one_pr();
    let pages: Vec<Vec<Value>> = (0..101)
        .map(|i| vec![check_run(i, &format!("c{i}"), "completed", Some("success"))])
        .collect();
    m.state().checks.insert("h1".into(), pages);
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    let ev = h.events();
    assert_eq!(
        methods(&ev),
        vec!["pr_updated", "diagnostic:ci_unavailable"]
    );
    assert!(
        ev[1]["params"]["message"]
            .as_str()
            .unwrap()
            .contains("more than 100 pages")
    );
}

#[test]
fn ci_transitions() {
    let m = one_pr();
    m.state().checks.insert(
        "h1".into(),
        vec![vec![check_run(1, "a", "in_progress", None)]],
    );
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    let set = |h: &H, sha: &str, runs: Vec<Value>| {
        h.mock.state().checks.insert(sha.into(), vec![runs]);
    };
    h.cycle();
    assert_eq!(
        methods(&h.events()),
        vec!["pr_updated", "ci_status:pending"]
    );
    h.cycle();
    assert!(h.events().is_empty(), "pending once");
    set(
        &h,
        "h1",
        vec![check_run(1, "a", "completed", Some("failure"))],
    );
    h.cycle();
    assert_eq!(methods(&h.events()), vec!["ci_status:failed"]);
    // Same-SHA rerun: queued → pending emitted → passed.
    set(&h, "h1", vec![check_run(2, "a", "queued", None)]);
    h.cycle();
    assert_eq!(methods(&h.events()), vec!["ci_status:pending"]);
    set(
        &h,
        "h1",
        vec![check_run(2, "a", "completed", Some("success"))],
    );
    h.cycle();
    assert_eq!(methods(&h.events()), vec!["ci_status:passed"]);
    // Mixed failure + pending stays pending; then failed once, both names.
    set(
        &h,
        "h1",
        vec![
            check_run(3, "a", "completed", Some("failure")),
            check_run(4, "b", "in_progress", None),
        ],
    );
    h.cycle();
    assert_eq!(methods(&h.events()), vec!["ci_status:pending"]);
    set(
        &h,
        "h1",
        vec![
            check_run(3, "a", "completed", Some("failure")),
            check_run(4, "b", "completed", Some("failure")),
        ],
    );
    h.cycle();
    let ev = h.events();
    assert_eq!(methods(&ev), vec!["ci_status:failed"]);
    assert_eq!(
        ev[0]["params"]["failed_checks"].as_array().unwrap().len(),
        2
    );
    h.cycle();
    assert!(h.events().is_empty());
    // A failed-name change while settled → a second `failed` (acknowledged).
    set(
        &h,
        "h1",
        vec![
            check_run(3, "a", "completed", Some("success")),
            check_run(4, "b", "completed", Some("failure")),
        ],
    );
    h.cycle();
    assert_eq!(methods(&h.events()), vec!["ci_status:failed"]);

    // Head change: state resets and the old SHA's URLs are pruned.
    let old_checks = format!("https://api.github.com{BASE}/commits/h1/check-runs?per_page=100");
    assert!(h.watcher.cache().get(&old_checks).is_some());
    h.mock.state().pulls.insert(1, pull(1, "ab/b", "h2"));
    set(
        &h,
        "h2",
        vec![check_run(9, "a", "completed", Some("success"))],
    );
    h.cycle();
    let ev = h.events();
    assert_eq!(methods(&ev), vec!["pr_updated", "ci_status:passed"]);
    assert_eq!(changes(&ev[0]), vec!["head_changed"]);
    assert_eq!(ev[1]["params"]["head_sha"], "h2");
    assert!(
        h.watcher.cache().get(&old_checks).is_none(),
        "old-SHA CI pruned"
    );
    assert!(
        h.watcher
            .cache()
            .get(&format!(
                "https://api.github.com{BASE}/commits/h1/status?per_page=100"
            ))
            .is_none()
    );

    // No checks → no event.
    let mut h = harness(one_pr(), vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    assert_eq!(methods(&h.events()), vec!["pr_updated"]);
}

#[test]
fn discovery_by_branch_then_pull_polling() {
    let m = MockForge::new();
    m.state().pulls.insert(3, pull(3, "ab/b", "h1"));
    let mut h = harness(m, vec![tb("b", "ab/b", None)]);
    h.cycle();
    let ev = h.events();
    assert_eq!(methods(&ev), vec!["pr_updated"]);
    assert_eq!(changes(&ev[0]), vec!["discovered"]);
    assert_eq!(ev[0]["params"]["pr"]["number"], 3);
    let log = h.mock.log();
    assert_eq!(
        log[0].path,
        format!("{BASE}/pulls?state=open&head=o%3Aab%2Fb&per_page=100")
    );
    assert_eq!(log[1].route(), format!("{BASE}/pulls/3"));
    let bw = h.watcher.build("b").unwrap();
    assert!(bw.state.discovered);
    assert!(
        !bw.owned.contains_key(&ResourceKey::Discovery),
        "discovery URLs pruned"
    );
    assert!(
        h.watcher
            .cache()
            .get(&format!(
                "https://api.github.com{BASE}/pulls?state=open&head=o%3Aab%2Fb&per_page=100"
            ))
            .is_none()
    );
    h.mock.clear_log();
    h.cycle();
    assert!(
        h.mock.log().iter().all(|e| !e.path.contains("head=")),
        "next cycle polls the PR"
    );
}

#[test]
fn change_tags_and_updated_at_only_is_silent() {
    let mut h = harness(one_pr(), vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    h.events();
    h.mock.state().pulls.get_mut(&1).unwrap()["updated_at"] = json!("2026-02-01T00:00:00Z");
    h.cycle();
    assert!(h.events().is_empty());
    {
        let mut st = h.mock.state();
        let p = st.pulls.get_mut(&1).unwrap();
        p["mergeable"] = json!(false);
        p["base"]["ref"] = json!("dev");
    }
    h.cycle();
    let ev = h.events();
    assert_eq!(
        changes(&ev[0]),
        vec!["base_changed", "merge_conflict_detected"]
    );
}

#[test]
fn reviews_comments_bot_tagging_and_order() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    // Added after start (Live): every item is emitted.
    let mut h = harness(m, vec![]);
    {
        let mut st = h.mock.state();
        st.reviews.insert(
            1,
            vec![
                review(10, "COMMENTED", "", "alice", "2026-01-01T00:00:03Z"),
                review(
                    11,
                    "CHANGES_REQUESTED",
                    "fix",
                    "alice",
                    "2026-01-01T00:00:02Z",
                ),
            ],
        );
        st.review_comments.insert(
            1,
            vec![comment(
                20,
                "nit",
                "ci[bot]",
                "User",
                "2026-01-01T00:00:04Z",
            )],
        );
        st.issue_comments.insert(
            1,
            vec![
                comment(30, "hi", "app", "Bot", "2026-01-01T00:00:01Z"),
                comment(31, "human", "bob", "User", "2026-01-01T00:00:05Z"),
            ],
        );
    }
    h.set_tracked(vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    let ev = h.events();
    let reviews: Vec<&Value> = ev
        .iter()
        .filter(|e| e["method"] == "event.pr_review")
        .collect();
    let ids: Vec<&str> = reviews
        .iter()
        .map(|e| e["params"]["event_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![
            "issue_comment:30",
            "review:11",
            "review_comment:20",
            "issue_comment:31"
        ]
    );
    let bots: Vec<bool> = reviews
        .iter()
        .map(|e| e["params"]["author_is_bot"].as_bool().unwrap())
        .collect();
    assert_eq!(bots, vec![true, false, true, false]);
    assert_eq!(reviews[1]["params"]["state"], "changes_requested");
    assert_eq!(reviews[0]["params"]["kind"], "comment");
    h.cycle();
    assert!(h.events().is_empty());
}

/// forge.md §7.1: agent posts share the human's login; the adapter still
/// emits them, flagged `agent_authored` from the full body's first line.
#[test]
fn agent_authored_flag_on_wire() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    let mut h = harness(m, vec![]);
    h.mock.state().issue_comments.insert(
        1,
        vec![
            comment(
                40,
                "🤖 Autobuild · lead · b\nAddressed in abc1234",
                "alice",
                "User",
                "2026-01-01T00:00:01Z",
            ),
            comment(
                41,
                "<!-- autobuild -->\nFixed",
                "alice",
                "User",
                "2026-01-01T00:00:02Z",
            ),
            comment(42, "please fix", "alice", "User", "2026-01-01T00:00:03Z"),
            comment(
                43,
                "> 🤖 Autobuild · lead · b\n\nI disagree",
                "alice",
                "User",
                "2026-01-01T00:00:04Z",
            ),
        ],
    );
    h.set_tracked(vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    let ev = h.events();
    let reviews: Vec<&Value> = ev
        .iter()
        .filter(|e| e["method"] == "event.pr_review")
        .collect();
    let ids: Vec<&str> = reviews
        .iter()
        .map(|e| e["params"]["event_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![
            "issue_comment:40",
            "issue_comment:41",
            "issue_comment:42",
            "issue_comment:43"
        ]
    );
    let flags: Vec<bool> = reviews
        .iter()
        .map(|e| e["params"]["agent_authored"].as_bool().unwrap())
        .collect();
    assert_eq!(flags, vec![true, true, false, false]);
    assert!(
        reviews
            .iter()
            .all(|e| e["params"]["author_is_bot"] == false && e["params"]["author"] == "alice")
    );
}

/// Live mode: dismissed reviews and empty `COMMENTED` wrappers are marked
/// seen, so a wrapper later edited to gain text is never surfaced as new.
#[test]
fn live_seen_only_items_stay_seen_after_edit() {
    let m = one_pr();
    m.state().reviews.insert(
        1,
        vec![
            review(10, "COMMENTED", "", "alice", "t1"),
            review(12, "DISMISSED", "stale", "bob", "t1"),
        ],
    );
    let mut h = harness(m, vec![]);
    h.set_tracked(vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    assert!(review_ids(&h.events()).is_empty());
    let seen = &h.watcher.build("b").unwrap().state.review.seen;
    assert!(seen.contains("review:10") && seen.contains("review:12"));
    h.mock.state().reviews.insert(
        1,
        vec![
            review(10, "COMMENTED", "now with text", "alice", "t1"),
            review(12, "DISMISSED", "stale", "bob", "t1"),
            review(13, "APPROVED", "ok", "carol", "t2"),
        ],
    );
    h.cycle();
    assert_eq!(review_ids(&h.events()), vec!["review:13"]);
}

/// Rejects the `n`th publish (1-based) and records every publish's size.
struct RejectNth<'a> {
    inner: &'a WatchShared,
    n: usize,
    sizes: Mutex<Vec<usize>>,
}

impl Publisher for RejectNth<'_> {
    fn admit(&self, t: &SessionToken, b: &Binding, p: Option<u64>) -> bool {
        self.inner.admit(t, b, p)
    }
    fn publish(&self, t: &SessionToken, b: &Binding, p: Option<u64>, lines: &[Vec<u8>]) -> bool {
        let mut sizes = self.sizes.lock().unwrap();
        sizes.push(lines.len());
        sizes.len() != self.n && self.inner.publish(t, b, p, lines)
    }
    fn publish_session(&self, t: &SessionToken, lines: &[Vec<u8>]) -> bool {
        self.inner.publish_session(t, lines)
    }
    fn active(&self, t: &SessionToken) -> bool {
        self.inner.active(t)
    }
}

/// A fenced Live seen-only commit records nothing and stops the build's
/// review publication for the cycle.
#[test]
fn live_seen_only_commit_is_fenced() {
    let m = one_pr();
    m.state().reviews.insert(
        1,
        vec![
            review(10, "COMMENTED", "", "alice", "t1"),
            review(13, "APPROVED", "ok", "carol", "t2"),
        ],
    );
    let mut h = harness(m, vec![]);
    h.set_tracked(vec![tb("b", "ab/b", Some(1))]);
    // Publish 1: lifecycle/CI batch; publish 2: the seen-only commit.
    let shared = h.shared.clone();
    let publ = RejectNth {
        inner: shared.as_ref(),
        n: 2,
        sizes: Mutex::new(Vec::new()),
    };
    h.cycle_with(&publ);
    assert_eq!(publ.sizes.lock().unwrap()[1], 0, "empty seen-only publish");
    assert_eq!(
        publ.sizes.lock().unwrap().len(),
        2,
        "nothing after the fence"
    );
    assert!(review_ids(&h.events()).is_empty());
    assert!(h.watcher.build("b").unwrap().state.review.seen.is_empty());
    // The next (admitted) cycle commits the wrapper and emits the review.
    h.cycle();
    assert_eq!(review_ids(&h.events()), vec!["review:13"]);
    assert!(
        h.watcher
            .build("b")
            .unwrap()
            .state
            .review
            .seen
            .contains("review:10")
    );
}

fn history(m: &MockForge, pr: u64) {
    let mut st = m.state();
    st.reviews
        .insert(pr, vec![review(1, "APPROVED", "old", "alice", "t1")]);
    st.issue_comments
        .insert(pr, vec![comment(2, "old", "bob", "User", "t1")]);
}

fn review_ids(ev: &[Value]) -> Vec<String> {
    ev.iter()
        .filter(|e| e["method"] == "event.pr_review")
        .map(|e| e["params"]["event_id"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn baseline_linked_at_start_is_silent_then_live() {
    let m = one_pr();
    history(&m, 1);
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    assert!(review_ids(&h.events()).is_empty());
    h.mock
        .state()
        .issue_comments
        .get_mut(&1)
        .unwrap()
        .push(comment(3, "new", "bob", "User", "t2"));
    h.cycle();
    assert_eq!(review_ids(&h.events()), vec!["issue_comment:3"]);
}

#[test]
fn baseline_partial_failure_records_nothing_and_retries() {
    let m = one_pr();
    history(&m, 1);
    m.inject(
        "/issues/1/comments",
        json_resp(500, json!({"message": "x"})),
    );
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    assert!(review_ids(&h.events()).is_empty());
    let bw = h.watcher.build("b").unwrap();
    assert!(bw.state.review.baseline && bw.state.review.seen.is_empty());
    h.cycle();
    assert!(review_ids(&h.events()).is_empty(), "old items still silent");
    assert!(!h.watcher.build("b").unwrap().state.review.baseline);
    h.mock
        .state()
        .reviews
        .get_mut(&1)
        .unwrap()
        .push(review(4, "APPROVED", "new", "c", "t3"));
    h.cycle();
    assert_eq!(review_ids(&h.events()), vec!["review:4"]);

    // Malformed review comments → the same retry behaviour.
    let m = one_pr();
    history(&m, 1);
    m.inject(
        "/pulls/1/comments",
        json_resp(200, json!({"not": "an array"})),
    );
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    let ev = h.events();
    assert!(methods(&ev).contains(&"diagnostic:list_unavailable".to_owned()));
    assert!(h.watcher.build("b").unwrap().state.review.baseline);
    h.cycle();
    assert!(review_ids(&h.events()).is_empty());
    assert!(!h.watcher.build("b").unwrap().state.review.baseline);
}

#[test]
fn pending_review_at_startup_emits_once_when_submitted() {
    let m = one_pr();
    m.state()
        .reviews
        .insert(1, vec![review(7, "PENDING", "draft", "alice", "")]);
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    h.cycle();
    assert!(review_ids(&h.events()).is_empty());
    h.mock
        .state()
        .reviews
        .insert(1, vec![review(7, "APPROVED", "ok", "alice", "t9")]);
    h.cycle();
    assert_eq!(review_ids(&h.events()), vec!["review:7"]);
    h.cycle();
    assert!(review_ids(&h.events()).is_empty());
}

#[test]
fn baseline_with_delayed_discovery() {
    // First successful discovery is empty; the PR appears later → Live.
    let mut h = harness(MockForge::new(), vec![tb("b", "ab/b", None)]);
    h.cycle();
    h.cycle();
    {
        let mut st = h.mock.state();
        st.pulls.insert(4, pull(4, "ab/b", "h1"));
    }
    history(&h.mock, 4);
    h.cycle();
    assert_eq!(review_ids(&h.events()), vec!["review:1", "issue_comment:2"]);

    // Present at the first successful discovery → baseline, silent.
    let m = MockForge::new();
    m.state().pulls.insert(4, pull(4, "ab/b", "h1"));
    history(&m, 4);
    let mut h = harness(m, vec![tb("b", "ab/b", None)]);
    h.cycle();
    assert!(review_ids(&h.events()).is_empty());

    // First discovery fails (outage), then succeeds with the PR → baseline.
    let m = MockForge::new();
    m.state().pulls.insert(4, pull(4, "ab/b", "h1"));
    history(&m, 4);
    m.inject("/pulls", json_resp(503, json!({})));
    let mut h = harness(m, vec![tb("b", "ab/b", None)]);
    h.cycle();
    h.cycle();
    assert!(review_ids(&h.events()).is_empty());
    assert!(h.watcher.build("b").unwrap().state.discovered);
}

#[test]
fn set_tracked_addition_and_relink_emit_existing_items() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    m.state().pulls.insert(2, pull(2, "ab/b", "h2"));
    history(&m, 1);
    history(&m, 2);
    let mut h = harness(m, vec![]);
    h.set_tracked(vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    assert_eq!(review_ids(&h.events()), vec!["review:1", "issue_comment:2"]);
    let pr1 = format!("https://api.github.com{BASE}/pulls/1");
    assert!(h.watcher.cache().get(&pr1).is_some());
    // Relink 1 → 2: PR 2's items are emitted (ids shared by coincidence too).
    h.set_tracked(vec![tb("b", "ab/b", Some(2))]);
    h.cycle();
    let ev = h.events();
    assert_eq!(review_ids(&ev), vec!["review:1", "issue_comment:2"]);
    assert_eq!(ev[0]["params"]["pr"]["number"], 2);
    assert!(h.watcher.cache().get(&pr1).is_none(), "PR 1 URLs pruned");
}

#[test]
fn host_link_of_discovered_pr_keeps_state() {
    let m = MockForge::new();
    m.state().pulls.insert(7, pull(7, "ab/b", "h1"));
    let mut h = harness(m, vec![tb("b", "ab/b", None)]);
    h.cycle();
    h.events();
    let before = h.watcher.cache().len();
    h.set_tracked(vec![tb("b", "ab/b", Some(7))]);
    h.cycle();
    assert!(h.events().is_empty(), "nothing re-emitted");
    let bw = h.watcher.build("b").unwrap();
    assert!(!bw.state.discovered);
    assert!(bw.state.last.is_some());
    assert_eq!(h.watcher.cache().len(), before);
}

#[test]
fn external_merge_close_and_reopen() {
    let mut h = harness(one_pr(), vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    h.events();
    {
        let mut st = h.mock.state();
        let p = st.pulls.get(&1).unwrap().clone();
        st.pulls.insert(1, merged(p, "m1"));
    }
    h.cycle();
    let ev = h.events();
    assert_eq!(methods(&ev), vec!["pr_updated", "pr_merged"]);
    assert_eq!(changes(&ev[0]), vec!["merged"]);
    assert_eq!(ev[1]["params"]["merge_commit_sha"], "m1");
    assert_eq!(ev[1]["params"]["merged_by"], "alice");
    assert_eq!(ev[1]["params"]["target_branch"], "main");
    h.mock.clear_log();
    h.cycle();
    h.cycle();
    assert_eq!(h.requests(), 0, "no requests once merged");

    let mut h = harness(one_pr(), vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    h.events();
    h.mock.state().pulls.get_mut(&1).unwrap()["state"] = json!("closed");
    h.cycle();
    assert_eq!(methods(&h.events()), vec!["pr_updated", "pr_closed"]);
    h.mock.clear_log();
    h.cycle();
    assert_eq!(h.requests(), 1, "closed: only the PR");
    h.mock.state().pulls.get_mut(&1).unwrap()["state"] = json!("open");
    h.cycle();
    let ev = h.events();
    assert_eq!(changes(&ev[0]), vec!["reopened"]);
}

fn rate_limited_403(reset: u64) -> ab_github::RawResponse {
    json_resp(403, json!({"message": "API rate limit exceeded"}))
        .with_header("x-ratelimit-remaining", "0")
        .with_header("x-ratelimit-limit", "5000")
        .with_header("x-ratelimit-reset", reset.to_string())
}

#[test]
fn rate_limit_backoff_and_recovery() {
    let m = one_pr();
    m.inject("/pulls/1", rate_limited_403(T0 + 120));
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    let out = h.cycle();
    assert_eq!(methods(&h.events()), vec!["diagnostic:rate_limited"]);
    assert!(out.next_delay >= Duration::from_secs(120), "{out:?}");
    assert!(
        out.min_delay >= Duration::from_secs(120),
        "early wakes respect the cooldown"
    );
    h.mock.clear_log();
    h.clock.advance(Duration::from_secs(60));
    h.cycle();
    assert_eq!(h.requests(), 0, "refused locally during the cooldown");
    assert!(h.events().is_empty(), "deduplicated");
    h.clock.advance(Duration::from_secs(61));
    let out = h.cycle();
    let ev = h.events();
    assert_eq!(
        methods(&ev),
        vec!["pr_updated", "diagnostic:upstream_recovered"]
    );
    assert_eq!(out.next_delay, INTERVAL);

    // Secondary limit with Retry-After.
    let m = one_pr();
    m.inject(
        "/pulls/1",
        json_resp(429, json!({"message": "slow down"})).with_header("retry-after", "90"),
    );
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    let out = h.cycle();
    assert_eq!(methods(&h.events()), vec!["diagnostic:rate_limited"]);
    assert!(out.next_delay >= Duration::from_secs(90));

    // Pre-emptive: a successful response with zero remaining quota.
    let m = one_pr();
    let pr = pull(1, "ab/b", "h1");
    m.inject(
        "/pulls/1",
        json_resp(200, pr)
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-limit", "5000")
            .with_header("x-ratelimit-reset", (T0 + 300).to_string()),
    );
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    let out = h.cycle();
    let ev = h.events();
    assert_eq!(methods(&ev), vec!["pr_updated", "diagnostic:rate_limited"]);
    assert!(out.next_delay >= Duration::from_secs(299), "{out:?}");
}

#[test]
fn outage_unreachable_after_two_cycles_backoff_and_one_recovery() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    m.state().pulls.insert(2, pull(2, "ab/c", "h2"));
    for _ in 0..3 {
        m.inject(
            "/pulls/1",
            json_resp(503, json!({"message": "unavailable"})),
        );
    }
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1)), tb("c", "ab/c", Some(2))]);
    let o1 = h.cycle();
    assert!(h.events().is_empty(), "no diagnostic on cycle 1");
    assert_eq!(
        h.requests(),
        1,
        "the cycle aborts after the first outage error"
    );
    assert_eq!(o1.next_delay, INTERVAL);
    let o2 = h.cycle();
    assert_eq!(
        methods(&h.events()),
        vec!["diagnostic:upstream_unreachable"]
    );
    assert_eq!(o2.next_delay, INTERVAL * 2);
    let o3 = h.cycle();
    assert!(h.events().is_empty());
    assert_eq!(o3.next_delay, INTERVAL * 4);
    h.cycle();
    let ev = h.events();
    assert_eq!(
        methods(&ev),
        vec!["pr_updated", "pr_updated", "diagnostic:upstream_recovered"]
    );
    h.cycle();
    assert!(h.events().is_empty(), "one recovery");
}

#[test]
fn auth_error_and_pr_not_found() {
    let m = one_pr();
    m.inject(
        "/pulls/1",
        json_resp(401, json!({"message": "Bad credentials"})),
    );
    m.inject(
        "/pulls/1",
        json_resp(401, json!({"message": "Bad credentials"})),
    );
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    assert_eq!(methods(&h.events()), vec!["diagnostic:auth_error"]);
    h.cycle();
    assert!(h.events().is_empty());

    let m = MockForge::new();
    m.state().pulls.insert(2, pull(2, "ab/c", "h2"));
    let mut h = harness(m, vec![tb("b", "ab/b", Some(99)), tb("c", "ab/c", Some(2))]);
    h.cycle();
    let ev = h.events();
    assert_eq!(methods(&ev), vec!["diagnostic:pr_not_found", "pr_updated"]);
    h.cycle();
    assert!(
        h.events().is_empty(),
        "deduplicated; other builds still polled"
    );
}

#[test]
fn untrack_prunes_every_url_and_stops_requests() {
    let m = one_pr();
    m.state()
        .reviews
        .insert(1, vec![review(1, "APPROVED", "x", "a", "t")]);
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    assert_eq!(h.watcher.cache().len(), 6);
    h.set_tracked(vec![]);
    h.mock.clear_log();
    h.cycle();
    assert_eq!(h.watcher.cache().len(), 0);
    assert_eq!(h.requests(), 0);
}

/// Test 11: a new incarnation with identical fields is a full replacement.
#[test]
fn apply_tracked_new_incarnation_resets_everything() {
    let m = one_pr();
    m.state()
        .reviews
        .insert(1, vec![review(1, "APPROVED", "x", "a", "t")]);
    m.state().checks.insert(
        "h1".into(),
        vec![vec![check_run(1, "c", "completed", Some("success"))]],
    );
    let mut h = harness(m, vec![tb("b", "ab/b", Some(1))]);
    h.cycle();
    {
        let bw = h.watcher.build("b").unwrap();
        assert!(!bw.state.review.seen.is_empty());
        assert!(bw.state.ci_emitted.is_some());
        assert_eq!(bw.owned.len(), 6);
    }
    let inc = h.watcher.build("b").unwrap().binding.inc;
    h.watcher
        .apply_tracked(vec![(tb("b", "ab/b", Some(1)), inc + 1000)]);
    let bw = h.watcher.build("b").unwrap();
    assert_eq!(
        bw.state,
        BuildState {
            pr: Some(1),
            ..BuildState::default()
        }
    );
    assert!(!bw.state.review.baseline, "Live");
    assert!(bw.owned.is_empty());
    assert_eq!(h.watcher.cache().len(), 0);
}

/// Fences the session after `after` successful review-chunk publications.
struct FenceAfter<'a> {
    inner: &'a WatchShared,
    after: usize,
    review_publishes: AtomicUsize,
    shared_cut: &'a (dyn Fn() + Sync),
}

impl Publisher for FenceAfter<'_> {
    fn admit(&self, t: &SessionToken, b: &Binding, p: Option<u64>) -> bool {
        self.inner.admit(t, b, p)
    }
    fn publish(&self, t: &SessionToken, b: &Binding, p: Option<u64>, lines: &[Vec<u8>]) -> bool {
        let is_review = lines
            .first()
            .is_some_and(|l| String::from_utf8_lossy(l).contains("event.pr_review"));
        if is_review && self.review_publishes.load(Ordering::SeqCst) == self.after {
            (self.shared_cut)();
        }
        let ok = self.inner.publish(t, b, p, lines);
        if ok && is_review {
            self.review_publishes.fetch_add(1, Ordering::SeqCst);
        }
        ok
    }
    fn publish_session(&self, t: &SessionToken, lines: &[Vec<u8>]) -> bool {
        self.inner.publish_session(t, lines)
    }
    fn active(&self, t: &SessionToken) -> bool {
        self.inner.active(t)
    }
}

#[test]
fn review_batching_in_chunks_and_fence_between_chunks() {
    let comments: Vec<Value> = (0..120)
        .map(|i| {
            comment(
                i + 1,
                "c",
                "bob",
                "User",
                &format!("2026-01-01T00:{:02}:{:02}Z", i / 60, i % 60),
            )
        })
        .collect();
    let m = one_pr();
    m.state().issue_comments.insert(1, comments.clone());
    let mut h = harness(m, vec![]);
    h.set_tracked(vec![tb("b", "ab/b", Some(1))]);
    let shared = h.shared.clone();
    let publ = FenceAfter {
        inner: &shared,
        after: usize::MAX,
        review_publishes: AtomicUsize::new(0),
        shared_cut: &|| {},
    };
    h.cycle_with(&publ);
    assert_eq!(
        publ.review_publishes.load(Ordering::SeqCst),
        3,
        "50 + 50 + 20"
    );
    assert_eq!(review_ids(&h.events()).len(), 120);

    // Fence explicitly after chunk 1: only 50 ids committed, nothing more.
    let m = one_pr();
    m.state().issue_comments.insert(1, comments);
    let mut h = harness(m, vec![]);
    h.set_tracked(vec![tb("b", "ab/b", Some(1))]);
    let shared = h.shared.clone();
    let cut = {
        let shared = shared.clone();
        move || {
            shared
                .set_tracked(vec![], |_| b"{\"ack\":true}\n".to_vec())
                .unwrap()
        }
    };
    let publ = FenceAfter {
        inner: &shared,
        after: 1,
        review_publishes: AtomicUsize::new(0),
        shared_cut: &cut,
    };
    h.cycle_with(&publ);
    assert_eq!(review_ids(&h.events()).len(), 50);
    assert_eq!(h.watcher.build("b").unwrap().state.review.seen.len(), 50);
}

#[test]
fn config_error_is_reported_once_without_requests() {
    let sink = Sink::default();
    let shared = Arc::new(WatchShared::new(Arc::new(Output::new(Box::new(
        sink.clone(),
    )))));
    let info = shared
        .start(vec![tb("b", "ab/b", Some(1))], b"{}\n")
        .unwrap();
    let mut w = Watcher::new(
        Err("no repo".into()),
        info.token.clone(),
        INTERVAL,
        info.initial,
    );
    for _ in 0..3 {
        let (snap, _) = shared.snapshot(&info.token).unwrap();
        w.apply_tracked(snap);
        w.poll_cycle(shared.as_ref());
    }
    let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    assert_eq!(text.matches("config_error").count(), 1, "{text}");
}

#[test]
fn host_link_of_another_pr_resets_and_prunes() {
    let m = MockForge::new();
    m.state().pulls.insert(7, pull(7, "ab/b", "h7"));
    m.state().pulls.insert(8, pull(8, "ab/other", "h8"));
    history(&m, 8);
    let mut h = harness(m, vec![tb("b", "ab/b", None)]);
    h.cycle();
    h.events();
    let pr7 = format!("https://api.github.com{BASE}/pulls/7");
    assert!(h.watcher.cache().get(&pr7).is_some());
    let inc = h.watcher.build("b").unwrap().binding.inc;
    h.set_tracked(vec![tb("b", "ab/b", Some(8))]);
    h.cycle();
    let bw = h.watcher.build("b").unwrap();
    assert_eq!(bw.binding.inc, inc, "incarnation retained for None → Some");
    assert_eq!(bw.state.pr, Some(8));
    assert!(!bw.state.discovered);
    assert!(h.watcher.cache().get(&pr7).is_none(), "PR 7 URLs pruned");
    let ev = h.events();
    assert_eq!(ev[0]["params"]["pr"]["number"], 8);
    assert_eq!(
        review_ids(&ev),
        vec!["review:1", "issue_comment:2"],
        "Live after relink"
    );
}

#[test]
fn cancelled_classifies_as_fenced() {
    let err = PageError::Api(GitHubApiError::Cancelled);
    for res in [Res::Discovery, Res::Pull(7), Res::Ci(7), Res::Lists(7)] {
        assert!(matches!(classify(&err, res), Class::Fenced));
    }
}
