//! Watch fencing and concurrency: gated requests against session and
//! binding replacement, writer backpressure and failure.
//!
//! Server-level tests run `run(...)` in-process over pipes; the incarnation
//! (ABA) and writer tests drive `WatchShared` + `Watcher` directly with a
//! recording publisher. Requests are attributed to threads only through
//! `FakeGitHubTransport` (the mock runs on the calling poller thread).

mod support;

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use ab_forge_github::Output;
use ab_forge_github::watch::engine::{WatchCtx, Watcher};
use ab_forge_github::watch::run_loop;
use ab_forge_github::watch::shared::{Binding, Publisher, SessionToken, WatchShared};
use ab_forge_protocol::TrackedBuild;
use ab_github::testing::{FakeCommandRunner, FakeGitHubTransport};
use ab_github::{EnvSource, GitHubClient, Method, SystemClock};
use serde_json::{Value, json};
use support::harness::{Adapter, Opts, Stdout, WAIT, Writer, tracked};
use support::mock_forge::*;

fn opts_poll(poll: Duration) -> Opts {
    Opts {
        poll: Some(poll),
        ..Opts::default()
    }
}

fn is_event(v: &Value, method: &str) -> bool {
    v["method"] == method
}

fn requests_from_after(mock: &MockForge, thread: ThreadId, after: usize) -> Vec<LogEntry> {
    mock.log()
        .into_iter()
        .skip(after)
        .filter(|e| e.thread == thread)
        .collect()
}

fn gated_thread(mock: &MockForge, route: &str) -> (ThreadId, usize) {
    let log = mock.log();
    let idx = log
        .iter()
        .position(|e| e.route() == route)
        .expect("gated request logged");
    (log[idx].thread, log.len())
}

// ---------- server-level fencing (run over pipes) ----------

/// Test 1: remove during a poll.
#[test]
fn remove_during_poll_publishes_nothing_and_stops() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    let gate = m.gate("/repos/o/r/pulls/1");
    let mut a = Adapter::start(m, opts_poll(Duration::from_secs(60)));
    a.result(
        "watch.start",
        json!({"tracked": [tracked("b", "ab/b", Some(1))]}),
    );
    gate.wait_entered(WAIT);
    let t0 = Instant::now();
    let ack = a.result("watch.set_tracked", json!({"tracked": []}));
    assert_eq!(ack, json!({"tracked_count": 0}));
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "ack while the gate is held"
    );
    let (thread, after) = gated_thread(&a.mock, "/repos/o/r/pulls/1");
    gate.release(Some(json_resp(200, merged(pull(1, "ab/b", "h1"), "m1"))));
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        a.events()
            .iter()
            .all(|e| !is_event(e, "event.pr_updated") && !is_event(e, "event.pr_merged"))
    );
    assert!(
        requests_from_after(&a.mock, thread, after).is_empty(),
        "no request after release"
    );
    a.close().unwrap();
}

/// Test 2: relink during a poll.
#[test]
fn relink_during_poll_fences_old_pr_and_polls_new() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    m.state().pulls.insert(2, pull(2, "ab/b", "h2"));
    let gate = m.gate("/repos/o/r/pulls/1");
    let mut a = Adapter::start(m, opts_poll(Duration::from_secs(60)));
    a.result(
        "watch.start",
        json!({"tracked": [tracked("b", "ab/b", Some(1))]}),
    );
    gate.wait_entered(WAIT);
    a.result(
        "watch.set_tracked",
        json!({"tracked": [tracked("b", "ab/b", Some(2))]}),
    );
    let (thread, after) = gated_thread(&a.mock, "/repos/o/r/pulls/1");
    gate.release(Some(json_resp(200, merged(pull(1, "ab/b", "h1"), "m1"))));
    let lines = a.wait_until(Duration::from_secs(5), |l| {
        l.iter()
            .any(|e| is_event(e, "event.pr_updated") && e["params"]["pr"]["number"] == 2)
    });
    assert!(
        lines
            .iter()
            .all(|e| e["params"]["pr"]["number"] != 1 && e["params"]["pr_number"] != 1),
        "{lines:#?}"
    );
    assert!(!lines.iter().any(|e| is_event(e, "event.pr_merged")));
    let later = requests_from_after(&a.mock, thread, after);
    assert!(
        later
            .iter()
            .all(|e| !e.route().starts_with("/repos/o/r/pulls/1")),
        "{later:?}"
    );
    assert!(later.iter().any(|e| e.route() == "/repos/o/r/pulls/2"));
    a.close().unwrap();
}

/// Test 4: stop → start while the old request stays blocked.
#[test]
fn stop_then_start_old_session_is_inert() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    let gate = m.gate("/repos/o/r/pulls/1");
    let mut a = Adapter::start(m, opts_poll(Duration::from_secs(60)));
    a.result(
        "watch.start",
        json!({"tracked": [tracked("b", "ab/b", Some(1))]}),
    );
    gate.wait_entered(WAIT);
    let (old_thread, _) = gated_thread(&a.mock, "/repos/o/r/pulls/1");
    assert_eq!(
        a.result("watch.stop", json!({})),
        json!({"watching": false})
    );
    a.result(
        "watch.start",
        json!({"tracked": [tracked("b", "ab/b", Some(1))]}),
    );
    // Session 2 (a different thread) polls normally.
    let lines = a.wait_until(WAIT, |l| l.iter().any(|e| is_event(e, "event.pr_updated")));
    let new_requests: Vec<_> = a
        .mock
        .log()
        .into_iter()
        .filter(|e| e.thread != old_thread)
        .collect();
    assert!(!new_requests.is_empty());
    let after = a.mock.log().len();
    gate.release(Some(json_resp(200, merged(pull(1, "ab/b", "h1"), "m1"))));
    std::thread::sleep(Duration::from_millis(500));
    assert!(a.lines().iter().all(|e| !is_event(e, "event.pr_merged")));
    assert_eq!(
        a.events().len(),
        lines.iter().filter(|l| l.get("method").is_some()).count()
    );
    assert!(requests_from_after(&a.mock, old_thread, after).is_empty());
    a.close().unwrap();
}

/// Test 5: stop, then nothing; plus EOF exits Ok while gated.
#[test]
fn stop_without_start_and_eof_while_gated() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    let gate = m.gate("/repos/o/r/pulls/1");
    let mut a = Adapter::start(m, opts_poll(Duration::from_secs(60)));
    a.result(
        "watch.start",
        json!({"tracked": [tracked("b", "ab/b", Some(1))]}),
    );
    gate.wait_entered(WAIT);
    let (thread, after) = gated_thread(&a.mock, "/repos/o/r/pulls/1");
    let stop_id = a.send("watch.stop", json!({}));
    a.wait_response(stop_id, WAIT);
    let n = a.lines().len();
    gate.release(None);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(a.lines().len(), n, "no line after the stop response");
    assert!(requests_from_after(&a.mock, thread, after).is_empty());
    a.close().unwrap();

    // EOF while the poller is still gated.
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    let gate = m.gate("/repos/o/r/pulls/1");
    let mut a = Adapter::start(m, opts_poll(Duration::from_secs(60)));
    a.result(
        "watch.start",
        json!({"tracked": [tracked("b", "ab/b", Some(1))]}),
    );
    gate.wait_entered(WAIT);
    a.close().unwrap();
    gate.release(None);
}

/// Test 7 + interleaving: the start response precedes every event, and every
/// line parses during a fast burst; no event follows the stop response.
#[test]
fn start_response_first_and_interleaved_burst() {
    let m = MockForge::new();
    for n in 1..=3 {
        m.state()
            .pulls
            .insert(n, pull(n, &format!("ab/b{n}"), &format!("h{n}")));
        m.state().checks.insert(
            format!("h{n}"),
            vec![vec![check_run(n, "ci", "completed", Some("success"))]],
        );
    }
    let mut a = Adapter::start(m, opts_poll(Duration::from_millis(10)));
    let tr: Vec<Value> = (1..=3)
        .map(|n| tracked(&format!("b{n}"), &format!("ab/b{n}"), Some(n)))
        .collect();
    let start = a.send("watch.start", json!({"tracked": tr}));
    a.wait_until(WAIT, |l| {
        l.iter().filter(|e| e.get("method").is_some()).count() >= 6
    });
    let lines = a.lines();
    let start_pos = lines.iter().position(|v| v["id"] == start).unwrap();
    let first_event = lines
        .iter()
        .position(|v| v.get("method").is_some())
        .unwrap();
    assert!(start_pos < first_event);
    for i in 0..20 {
        let r = a.call("pr.get", json!({"pr_number": 1 + (i % 3)}));
        assert!(r.get("result").is_some());
        a.result("watch.set_tracked", json!({"tracked": tr}));
    }
    let stop = a.send("watch.stop", json!({}));
    a.wait_response(stop, WAIT);
    let n = a.lines().len();
    let pos = a.position_of(stop).unwrap();
    assert_eq!(pos, n - 1, "the stop response is the last line");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        a.lines().len(),
        n,
        "no notification after the stop response"
    );
    a.close().unwrap();
}

/// Writer EPIPE: the session is cancelled, the poller stops, and the next
/// RPC's failed response write ends `run` with `Ok`.
#[test]
fn writer_broken_pipe_cancels_watch_and_run_returns_ok() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    let gate = m.gate("/repos/o/r/pulls/1");
    let mut a = Adapter::start(m, opts_poll(Duration::from_millis(50)));
    a.result(
        "watch.start",
        json!({"tracked": [tracked("b", "ab/b", Some(1))]}),
    );
    gate.wait_entered(WAIT);
    let (thread, after) = gated_thread(&a.mock, "/repos/o/r/pulls/1");
    a.stdout.ctl.lock().unwrap().broken = true;
    gate.release(None);
    std::thread::sleep(Duration::from_millis(400));
    // The PR's batch (lifecycle + CI) is published after the CI fetches; the
    // failed write cancels the session, so the review lists are never fetched.
    let from_poller = requests_from_after(&a.mock, thread, after);
    assert!(
        from_poller.iter().all(|e| e.route().contains("/commits/")),
        "the poller stops after the failed publish: {from_poller:?}"
    );
    let n = a.mock.log().len();
    std::thread::sleep(Duration::from_millis(300));
    assert!(requests_from_after(&a.mock, thread, n).is_empty());
    a.send("no.such.method", json!({}));
    a.join().expect("BrokenPipe is a normal end of session");
}

// ---------- direct WatchShared + Watcher (incarnations, writer) ----------

#[derive(Clone, Debug)]
struct Rec {
    inc: u64,
    polled: Option<u64>,
    kind: &'static str,
    ok: bool,
}

struct Recording {
    inner: Arc<WatchShared>,
    log: Mutex<Vec<Rec>>,
}

impl Recording {
    fn push(&self, b: &Binding, polled: Option<u64>, kind: &'static str, ok: bool) -> bool {
        self.log.lock().unwrap().push(Rec {
            inc: b.inc,
            polled,
            kind,
            ok,
        });
        ok
    }
    fn recs(&self) -> Vec<Rec> {
        self.log.lock().unwrap().clone()
    }
}

impl Publisher for Recording {
    fn admit(&self, t: &SessionToken, b: &Binding, p: Option<u64>) -> bool {
        let ok = self.inner.admit(t, b, p);
        self.push(b, p, "admit", ok)
    }
    fn publish(&self, t: &SessionToken, b: &Binding, p: Option<u64>, lines: &[Vec<u8>]) -> bool {
        let ok = self.inner.publish(t, b, p, lines);
        self.push(b, p, "publish", ok)
    }
    fn publish_session(&self, t: &SessionToken, lines: &[Vec<u8>]) -> bool {
        self.inner.publish_session(t, lines)
    }
    fn active(&self, t: &SessionToken) -> bool {
        self.inner.active(t)
    }
}

struct Direct {
    mock: Arc<MockForge>,
    shared: Arc<WatchShared>,
    rec: Arc<Recording>,
    stdout: Arc<Stdout>,
    handle: Option<std::thread::JoinHandle<()>>,
}

fn tb(id: &str, branch: &str, pr: Option<u64>) -> TrackedBuild {
    serde_json::from_value(tracked(id, branch, pr)).unwrap()
}

impl Direct {
    fn start(mock: MockForge, tracked: Vec<TrackedBuild>, interval: Duration) -> Self {
        let mock = Arc::new(mock);
        let transport = Arc::new(FakeGitHubTransport::new());
        let m = mock.clone();
        transport.respond_with(move |req| m.handle(req));
        let mut env = HashMap::new();
        env.insert("GITHUB_TOKEN".to_string(), "t".to_string());
        let env: Arc<dyn EnvSource> = Arc::new(env);
        let clock = Arc::new(SystemClock);
        let client = GitHubClient::from_env(
            env,
            Arc::new(FakeCommandRunner::new()),
            clock.clone(),
            transport,
        )
        .build()
        .unwrap();
        let stdout = Arc::new(Stdout::default());
        let shared = Arc::new(WatchShared::new(Arc::new(Output::new(Box::new(Writer(
            stdout.clone(),
        ))))));
        let info = shared.start(tracked, b"{\"id\":\"start\"}\n").unwrap();
        let rec = Arc::new(Recording {
            inner: shared.clone(),
            log: Mutex::new(Vec::new()),
        });
        let ctx = WatchCtx {
            client: Arc::new(client),
            slug: "o/r".parse().unwrap(),
            clock,
        };
        let mut watcher = Watcher::new(Ok(ctx), info.token.clone(), interval, info.initial);
        let (s, r) = (shared.clone(), rec.clone());
        let handle = std::thread::spawn(move || run_loop(&s, r.as_ref(), &mut watcher));
        Self {
            mock,
            shared,
            rec,
            stdout,
            handle: Some(handle),
        }
    }

    fn set_tracked(&self, t: Vec<TrackedBuild>) {
        self.shared
            .set_tracked(t, |_| b"{\"id\":\"ack\"}\n".to_vec())
            .unwrap();
    }

    fn inc(&self, id: &str) -> u64 {
        self.shared.with_state(|st| st.tracked[id].inc)
    }

    fn lines(&self) -> Vec<Value> {
        let text = String::from_utf8(self.stdout.bytes.lock().unwrap().clone()).unwrap();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn events(&self) -> Vec<Value> {
        self.lines()
            .into_iter()
            .filter(|v| v.get("method").is_some())
            .collect()
    }

    fn wait_events(&self, timeout: Duration, f: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            let ev = self.events();
            if f(&ev) {
                return ev;
            }
            assert!(Instant::now() < deadline, "timed out: {ev:#?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn stop(mut self) {
        self.shared.stop(None).unwrap();
        if let Some(h) = self.handle.take() {
            let deadline = Instant::now() + WAIT;
            while !h.is_finished() {
                assert!(Instant::now() < deadline, "poller did not exit");
                std::thread::sleep(Duration::from_millis(5));
            }
            h.join().unwrap();
        }
    }
}

fn review_ids(ev: &[Value]) -> Vec<String> {
    ev.iter()
        .filter(|e| is_event(e, "event.pr_review"))
        .map(|e| e["params"]["event_id"].as_str().unwrap().to_owned())
        .collect()
}

#[derive(Clone, Copy, Debug)]
enum Variant {
    /// Gate `GET /pulls/1`; the gated response is merged.
    MergedPull,
    /// Gate the third baseline list; the old poll would seed `seen`.
    BaselineList,
}

fn aba(variant: Variant, swaps: &[Option<u64>]) {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    m.state().pulls.insert(2, pull(2, "ab/b", "h2"));
    m.state()
        .reviews
        .insert(1, vec![review(11, "APPROVED", "R1", "alice", "t1")]);
    let gated_route = match variant {
        Variant::MergedPull => "/repos/o/r/pulls/1",
        Variant::BaselineList => "/repos/o/r/issues/1/comments",
    };
    let gate = m.gate(gated_route);
    let d = Direct::start(m, vec![tb("b", "ab/b", Some(1))], Duration::from_secs(60));
    let inc_a = d.inc("b");
    gate.wait_entered(WAIT);
    let mut incs = vec![inc_a];
    for swap in swaps {
        match swap {
            None => d.set_tracked(vec![]),
            Some(n) => {
                d.set_tracked(vec![tb("b", "ab/b", Some(*n))]);
                incs.push(d.inc("b"));
            }
        }
    }
    let inc_c = d.inc("b");
    let mut distinct = incs.clone();
    distinct.dedup();
    assert_eq!(
        distinct.len(),
        incs.len(),
        "every swap minted a new incarnation: {incs:?}"
    );
    assert_ne!(inc_c, inc_a);
    let before_release = d.mock.log().len();
    let override_resp = match variant {
        Variant::MergedPull => Some(json_resp(200, merged(pull(1, "ab/b", "h1"), "m1"))),
        Variant::BaselineList => None,
    };
    let released = gate.release(override_resp);
    // The fresh incarnation: discovered + R1 exactly once (Live).
    let ev = d.wait_events(Duration::from_secs(5), |ev| !review_ids(ev).is_empty());
    let fresh_start = d.mock.log()[before_release..]
        .iter()
        .position(|e| e.route() == "/repos/o/r/pulls/1")
        .map(|i| before_release + i)
        .expect("fresh poll of PR 1");
    let log = d.mock.log();
    // Only the old cycle's in-flight call completed; nothing continued it.
    assert_eq!(
        fresh_start,
        before_release,
        "the first request after release is the fresh poll: {:?}",
        &log[before_release..]
    );
    assert!(
        log[fresh_start].if_none_match.is_none(),
        "unconditional: the old cache was pruned"
    );
    if let Variant::MergedPull = variant {
        let old_cycle: Vec<_> = log[..fresh_start]
            .iter()
            .filter(|e| e.route().contains("/commits/"))
            .collect();
        assert!(old_cycle.is_empty(), "{old_cycle:?}");
    }
    let _ = released;
    // Events after the last ack belong to the fresh incarnation only.
    let lines = d.lines();
    let last_ack = lines.iter().rposition(|l| l["id"] == "ack").unwrap();
    let fresh: Vec<Value> = lines[last_ack + 1..].to_vec();
    let all = d.events();
    assert!(
        !all.iter().any(|e| is_event(e, "event.pr_merged")),
        "{all:#?}"
    );
    assert!(!all.iter().any(|e| {
        e["params"]["changes"]
            .as_array()
            .is_some_and(|c| c.contains(&json!("merged")))
    }));
    let updates: Vec<_> = fresh
        .iter()
        .filter(|e| is_event(e, "event.pr_updated"))
        .collect();
    assert_eq!(updates.len(), 1, "{fresh:#?}");
    assert_eq!(updates[0]["params"]["changes"], json!(["discovered"]));
    assert_eq!(
        review_ids(&all),
        vec!["review:11"],
        "R1 exactly once, from the fresh (Live) incarnation"
    );
    assert_eq!(review_ids(&fresh), vec!["review:11"]);
    let _ = ev;
    assert!(
        log.iter()
            .all(|e| !e.route().starts_with("/repos/o/r/pulls/2")),
        "never saw PR 2"
    );
    // Every admit/publish carrying the stale incarnation after the swap failed.
    let stale: Vec<Rec> = d
        .rec
        .recs()
        .into_iter()
        .filter(|r| r.inc == inc_a)
        .collect();
    let after_swap: Vec<&Rec> = stale.iter().skip_while(|r| r.ok).collect();
    assert!(
        !after_swap.is_empty(),
        "the old poll attempted to publish: {stale:?}"
    );
    assert!(after_swap.iter().all(|r| !r.ok), "{stale:?}");
    d.stop();
}

/// Test 8: gated remove → re-add of the same binding.
#[test]
fn aba_remove_readd_merged_pull() {
    aba(Variant::MergedPull, &[None, Some(1)]);
}

#[test]
fn aba_remove_readd_baseline_list() {
    aba(Variant::BaselineList, &[None, Some(1)]);
}

/// Test 9: gated PR1 → PR2 → PR1.
#[test]
fn aba_pr1_pr2_pr1_merged_pull() {
    aba(Variant::MergedPull, &[Some(2), Some(1)]);
}

#[test]
fn aba_pr1_pr2_pr1_baseline_list() {
    aba(Variant::BaselineList, &[Some(2), Some(1)]);
}

/// The fresh cycle after a fenced poll starts within ~1s of the release
/// (with the acks already observed), not after `poll_interval`.
#[test]
fn fresh_poll_latency_after_release() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    let gate = m.gate("/repos/o/r/pulls/1");
    let d = Direct::start(m, vec![tb("b", "ab/b", Some(1))], Duration::from_secs(60));
    gate.wait_entered(WAIT);
    d.set_tracked(vec![]);
    d.set_tracked(vec![tb("b", "ab/b", Some(1))]);
    let n = d.mock.log().len();
    let released = gate.release(None);
    let deadline = released + Duration::from_secs(5);
    while d.mock.log().len() == n {
        assert!(Instant::now() < deadline, "no fresh poll");
        std::thread::sleep(Duration::from_millis(5));
    }
    let took = released.elapsed();
    assert!(
        took < Duration::from_millis(1800),
        "fresh cycle after {took:?}"
    );
    d.stop();
}

/// Test 10: retained-incarnation link, then flip-back / other link.
#[test]
fn retained_inc_link_variants() {
    let setup = || {
        let m = MockForge::new();
        m.state().pulls.insert(7, pull(7, "ab/b", "h7"));
        // PR 8 is on another branch, so discovery finds PR 7.
        m.state().pulls.insert(8, pull(8, "ab/other", "h8"));
        let gate = m.gate("/repos/o/r/pulls/7");
        let d = Direct::start(m, vec![tb("b", "ab/b", None)], Duration::from_secs(60));
        gate.wait_entered(WAIT);
        (d, gate)
    };
    // (a) The host links the discovered PR: same inc, the event is published.
    let (d, gate) = setup();
    let inc = d.inc("b");
    d.set_tracked(vec![tb("b", "ab/b", Some(7))]);
    assert_eq!(d.inc("b"), inc);
    gate.release(None);
    let ev = d.wait_events(WAIT, |ev| {
        ev.iter().any(|e| is_event(e, "event.pr_updated"))
    });
    assert_eq!(ev[0]["params"]["pr"]["number"], 7);
    assert!(
        d.rec
            .recs()
            .iter()
            .any(|r| r.inc == inc && r.polled == Some(7) && r.kind == "publish" && r.ok)
    );
    d.stop();

    // (b) Link then unlink: the inc advances and the old poll is fenced.
    let (d, gate) = setup();
    let inc = d.inc("b");
    d.set_tracked(vec![tb("b", "ab/b", Some(7))]);
    d.set_tracked(vec![tb("b", "ab/b", None)]);
    assert!(d.inc("b") > inc);
    gate.release(Some(json_resp(200, merged(pull(7, "ab/b", "h7"), "m7"))));
    // The gated merged response makes the old poll publish its terminal
    // batch; wait (bounded) until that publish is explicitly rejected.
    let old_publishes = || -> Vec<Rec> {
        d.rec
            .recs()
            .into_iter()
            .filter(|r| r.inc == inc && r.kind == "publish")
            .collect()
    };
    let deadline = Instant::now() + WAIT;
    while !old_publishes().iter().any(|r| !r.ok) {
        assert!(
            Instant::now() < deadline,
            "no rejected old-inc publish: {:?}",
            d.rec.recs()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let old = old_publishes();
    assert!(!old.is_empty() && old.iter().all(|r| !r.ok), "{old:?}");
    assert!(!d.events().iter().any(|e| is_event(e, "event.pr_merged")));
    d.stop();

    // (c) The host links another PR: inc retained, the (inc, polled=7) pair
    // is rejected, and the next cycle polls PR 8.
    let (d, gate) = setup();
    let inc = d.inc("b");
    d.set_tracked(vec![tb("b", "ab/b", Some(8))]);
    assert_eq!(d.inc("b"), inc);
    let n = d.mock.log().len();
    gate.release(None);
    let ev = d.wait_events(WAIT, |ev| {
        ev.iter().any(|e| is_event(e, "event.pr_updated"))
    });
    assert!(
        ev.iter().all(|e| e["params"]["pr"]["number"] != 7),
        "{ev:#?}"
    );
    assert_eq!(ev[0]["params"]["pr"]["number"], 8);
    // The old (inc, polled=7) pair is rejected after the link: its next
    // admission (the CI fetch) fails, so it never reaches publish.
    let pair: Vec<Rec> = d
        .rec
        .recs()
        .into_iter()
        .filter(|r| r.inc == inc && r.polled == Some(7))
        .collect();
    let after_link: Vec<&Rec> = pair.iter().skip_while(|r| r.ok).collect();
    assert!(
        !after_link.is_empty() && after_link.iter().all(|r| !r.ok),
        "{pair:?}"
    );
    assert!(
        !pair.iter().any(|r| r.kind == "publish" && r.ok),
        "{pair:?}"
    );
    let later = &d.mock.log()[n..];
    assert!(later.iter().any(|e| e.route() == "/repos/o/r/pulls/8"));
    assert!(
        !later
            .iter()
            .any(|e| e.route().starts_with("/repos/o/r/pulls/7")),
        "{later:?}"
    );
    d.stop();
}

/// Test 6: concurrent publish vs. removal—no B line ever follows the ack.
#[test]
fn ordering_stress_publish_vs_remove() {
    for _ in 0..200 {
        let stdout = Arc::new(Stdout::default());
        let shared = Arc::new(WatchShared::new(Arc::new(Output::new(Box::new(Writer(
            stdout.clone(),
        ))))));
        let info = shared
            .start(vec![tb("b", "ab/b", Some(1))], b"{\"id\":\"start\"}\n")
            .unwrap();
        let binding =
            shared.with_state(|st| Binding::of(&st.tracked["b"].entry, st.tracked["b"].inc));
        let s = shared.clone();
        let token = info.token.clone();
        let publisher = std::thread::spawn(move || {
            for _ in 0..1000 {
                if !s.publish(
                    &token,
                    &binding,
                    Some(1),
                    &[b"{\"method\":\"B\"}\n".to_vec()],
                ) {
                    break;
                }
            }
        });
        std::thread::yield_now();
        shared
            .set_tracked(vec![], |_| b"{\"id\":\"ack\"}\n".to_vec())
            .unwrap();
        publisher.join().unwrap();
        let text = String::from_utf8(stdout.bytes.lock().unwrap().clone()).unwrap();
        let ack = text.find("\"ack\"").unwrap();
        assert!(!text[ack..].contains("\"B\""));
    }
}

/// Δ2: a publish blocked on stdout holds `state`, so a concurrent
/// `set_tracked` waits; its ack follows the batch's lines.
#[test]
fn gated_writer_blocks_control_until_released() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    let gate = m.gate("/repos/o/r/pulls/1");
    let d = Direct::start(m, vec![tb("b", "ab/b", Some(1))], Duration::from_secs(60));
    gate.wait_entered(WAIT);
    d.stdout.ctl.lock().unwrap().block_next = true;
    gate.release(None);
    // Wait until the poller's publish is blocked inside `write`.
    let deadline = Instant::now() + WAIT;
    while !d.stdout.ctl.lock().unwrap().blocked {
        assert!(
            Instant::now() < deadline,
            "publish never reached the writer"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let (entered_tx, entered_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let s = d.shared.clone();
    let worker = std::thread::spawn(move || {
        entered_tx.send(()).unwrap();
        s.set_tracked(vec![], |_| b"{\"id\":\"ack\"}\n".to_vec())
            .unwrap();
        done_tx.send(()).unwrap();
    });
    entered_rx.recv_timeout(WAIT).unwrap();
    assert!(
        done_rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "set_tracked waits behind the blocked stdout write"
    );
    {
        let mut ctl = d.stdout.ctl.lock().unwrap();
        ctl.released = true;
    }
    d.stdout.cv.notify_all();
    done_rx.recv_timeout(WAIT).unwrap();
    worker.join().unwrap();
    let lines = d.lines();
    let ack = lines.iter().position(|l| l["id"] == "ack").unwrap();
    let update = lines
        .iter()
        .position(|l| is_event(l, "event.pr_updated"))
        .unwrap();
    assert!(update < ack, "{lines:#?}");
    d.stop();
}

/// Requests sent per thread stay attributable (the fake transport runs the
/// mock on the caller's thread).
#[test]
fn transport_attributes_requests_to_the_poller_thread() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    let d = Direct::start(m, vec![tb("b", "ab/b", Some(1))], Duration::from_secs(60));
    d.wait_events(WAIT, |ev| {
        ev.iter().any(|e| is_event(e, "event.pr_updated"))
    });
    let me = std::thread::current().id();
    let log = d.mock.log();
    assert!(
        log.iter()
            .all(|e| e.thread != me && e.thread == log[0].thread)
    );
    assert!(log.iter().all(|e| e.method == Method::Get));
    d.stop();
}
