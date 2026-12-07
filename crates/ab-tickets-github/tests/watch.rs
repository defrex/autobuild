//! Watch-engine tests: `WatchEngine::poll_once` over the stateful mock
//! (`fake_transport`) and a manual clock. No threads, no sleeps.

mod support;

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ab_github::EnvSource;
use ab_github::testing::{FakeCommandRunner, FakeGitHubTransport, ManualClock};
use ab_ticket_protocol::{DiagnosticLevel, InitializeParams, TicketListParams, WireTicket};
use ab_tickets_github::ops::Ctx;
use ab_tickets_github::watch::{Emit, PollOutcome, WatchEngine};
use serde_json::{Value, json};
use support::mock_github::{Ev, MockRepo, Shared, fake_transport, local, lock, shared};

const T0: u64 = 1_700_000_000;
const REPO: &str = "/repos/octo/widgets";

struct W {
    mock: Shared,
    transport: Arc<FakeGitHubTransport>,
    clock: Arc<ManualClock>,
    ctx: Arc<Ctx>,
    engine: WatchEngine,
}

fn ctx_for(mock: &Shared, config: Value) -> (Arc<Ctx>, Arc<ManualClock>, Arc<FakeGitHubTransport>) {
    let env: HashMap<String, String> =
        HashMap::from([("GITHUB_TOKEN".to_string(), "test-token".to_string())]);
    let env: Arc<dyn EnvSource> = Arc::new(env);
    let runner = Arc::new(FakeCommandRunner::new());
    runner.push_error(io::ErrorKind::NotFound, "no gh");
    let clock = Arc::new(ManualClock::at_epoch_secs(T0));
    let transport = fake_transport(mock.clone());
    let mut config = config;
    config["adapter"] = json!({"repo": "octo/widgets"});
    let params: InitializeParams = serde_json::from_value(json!({
        "protocol_version": 1,
        "repo_root": "/nonexistent/repo",
        "base_branch": "main",
        "config": config,
    }))
    .unwrap();
    let ctx = Ctx::new(&params, env, runner, clock.clone(), transport.clone());
    (Arc::new(ctx), clock, transport)
}

fn harness_with(mock: MockRepo, config: Value) -> W {
    let mock = shared(mock);
    let (ctx, clock, transport) = ctx_for(&mock, config);
    W {
        mock,
        transport,
        clock,
        ctx,
        engine: WatchEngine::new(),
    }
}

fn harness(mock: MockRepo) -> W {
    harness_with(mock, json!({}))
}

impl W {
    fn poll(&mut self) -> PollOutcome {
        self.engine.poll_once(&self.ctx, &|| false)
    }

    fn events(&mut self) -> Vec<Emit> {
        self.poll().events
    }

    /// Polls once and asserts it produced a snapshot; returns its tickets.
    fn snapshot(&mut self) -> Vec<WireTicket> {
        let out = self.poll();
        assert!(out.committed, "{out:?}");
        match out.events.as_slice() {
            [Emit::Snapshot(s)] => s.tickets.clone(),
            other => panic!("expected one snapshot, got {other:#?}"),
        }
    }

    fn mock(&self) -> std::sync::MutexGuard<'_, MockRepo> {
        lock(&self.mock)
    }

    fn requests(&self) -> usize {
        self.transport.request_count()
    }
}

fn upserts(events: &[Emit]) -> Vec<(String, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            Emit::Upsert(t) => Some((t.id.clone(), t.status.clone())),
            _ => None,
        })
        .collect()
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

fn diags(events: &[Emit]) -> Vec<(DiagnosticLevel, String, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            Emit::Diag(d) => Some((d.level, d.code.clone(), d.message.clone())),
            _ => None,
        })
        .collect()
}

fn codes(events: &[Emit]) -> Vec<String> {
    diags(events).into_iter().map(|(_, c, _)| c).collect()
}

fn s(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

/// A reopened issue whose `autobuild:ready` label postdates the reopen.
fn fresh_reopened(mock: &mut MockRepo) -> u64 {
    mock.add_issue_with(
        "fresh",
        "open",
        Some("reopened"),
        &["autobuild:ready"],
        vec![
            Ev::Labeled("autobuild:ready".into()),
            Ev::Reopened,
            Ev::Labeled("autobuild:ready".into()),
        ],
    )
}

fn four_open() -> MockRepo {
    let mut m = MockRepo::new();
    m.add_open("triage", &[]);
    m.add_open("ready", &["autobuild:ready"]);
    m.add_open("doing", &["autobuild:in-progress"]);
    m.add_open("later", &["autobuild:icebox"]);
    m
}

// --- W1: snapshot, then an idle poll costs nothing ---

#[test]
fn w1_snapshot_then_idle_poll_is_all_304() {
    let mut m = four_open();
    m.add_closed("old", Some("completed"), &[]);
    m.add_pr("a pr");
    let mut w = harness(m);
    let tickets = w.snapshot();
    let got: Vec<(String, String)> = tickets
        .iter()
        .map(|t| (t.id.clone(), t.status.clone()))
        .collect();
    assert_eq!(
        got,
        s(&[
            ("#1", "triage"),
            ("#2", "ready"),
            ("#3", "in_progress"),
            ("#4", "icebox")
        ])
    );
    assert!(w.engine.snapshot_sent());

    let (log_before, points_before) = {
        let m = w.mock();
        (m.log.len(), m.points())
    };
    for _ in 0..3 {
        let out = w.poll();
        assert!(out.committed);
        assert!(out.events.is_empty(), "{:#?}", out.events);
        assert_eq!(out.next_delay, Duration::from_secs(30));
    }
    let m = w.mock();
    let idle = &m.log[log_before..];
    // listing + 4 dependency lists per poll
    assert_eq!(idle.len(), 15, "{:#?}", m.request_log());
    assert!(idle.iter().all(|l| l.method == "GET"));
    assert!(
        idle.iter()
            .all(|l| l.if_none_match.is_some() && l.status == 304),
        "{idle:#?}"
    );
    assert_eq!(m.points(), points_before, "idle polls cost no points");
    assert_eq!(m.timeline_graphql_calls(), 0);
    assert_eq!(
        m.issue_list_graphql_calls(),
        0,
        "watch polls stay on the conditional REST listing"
    );
}

// --- W2: one edit, one upsert ---

#[test]
fn w2_one_label_edit_is_one_upsert() {
    let mut w = harness(four_open());
    w.snapshot();
    w.mock().issue_mut(1).labels.push("bug".into());
    let ev = w.events();
    assert_eq!(upserts(&ev), s(&[("#1", "triage")]));
    assert_eq!(ev.len(), 1, "{ev:#?}");
    match &ev[0] {
        Emit::Upsert(t) => assert_eq!(t.labels, ["bug"]),
        other => panic!("{other:?}"),
    }
    assert!(w.events().is_empty());
}

// --- W3: closed / deleted / transferred / listing lag ---

#[test]
fn w3_disappearances() {
    let mut w = harness(four_open());
    w.snapshot();
    {
        let mut m = w.mock();
        let i = m.issue_mut(2);
        i.state = "closed".into();
        i.state_reason = Some("completed".into());
        m.issues.remove(&3);
        m.issues.remove(&4);
        m.force_exact("GET", &format!("{REPO}/issues/4"), 1, 301);
    }
    let ev = w.events();
    assert_eq!(upserts(&ev), s(&[("#2", "done")]));
    assert_eq!(removed(&ev), s(&[("#3", "deleted"), ("#4", "transferred")]));
    assert_eq!(ev.len(), 3, "{ev:#?}");
    assert!(w.events().is_empty(), "each disappearance is reported once");
    assert_eq!(w.engine.last().keys().copied().collect::<Vec<_>>(), [1u64]);

    // Open but missing from the listing (lag): no event, kept.
    w.mock().listing_hidden.push(1);
    assert!(w.events().is_empty());
    assert!(w.engine.last().contains_key(&1));
    w.mock().listing_hidden.clear();
    assert!(w.events().is_empty());
}

#[test]
fn w3b_not_planned_closure_is_closed() {
    let mut w = harness(four_open());
    w.snapshot();
    {
        let mut m = w.mock();
        let i = m.issue_mut(1);
        i.state = "closed".into();
        i.state_reason = Some("not_planned".into());
    }
    assert_eq!(upserts(&w.events()), s(&[("#1", "closed")]));
}

// --- W4 / W8: quarantine, repair, diagnostic dedup and reappearance ---

#[test]
fn w4_w8_conflict_quarantines_repair_upserts_and_diags_dedup() {
    let mut w = harness(four_open());
    w.snapshot();
    w.mock().issue_mut(2).labels.push("autobuild:icebox".into());
    let ev = w.events();
    assert_eq!(removed(&ev), s(&[("#2", "quarantined")]));
    assert_eq!(codes(&ev), ["quarantined"]);
    assert!(diags(&ev)[0].2.contains("multiple autobuild state labels"));
    assert_eq!(diags(&ev)[0].0, DiagnosticLevel::Warn);
    // Still conflicting: nothing new.
    assert!(w.events().is_empty());

    w.mock()
        .issue_mut(2)
        .labels
        .retain(|l| l != "autobuild:icebox");
    let ev = w.events();
    assert_eq!(upserts(&ev), s(&[("#2", "ready")]));
    assert_eq!(ev.len(), 1);

    // The same diagnostic reappears once the conflict does.
    w.mock().issue_mut(2).labels.push("autobuild:icebox".into());
    let ev = w.events();
    assert_eq!(codes(&ev), ["quarantined"]);
    assert_eq!(removed(&ev), s(&[("#2", "quarantined")]));
}

// --- W5: T-26 transient relation failure carries forward ---

#[test]
fn w5_relation_5xx_carries_forward_with_one_diag() {
    let mut w = harness(four_open());
    w.snapshot();
    w.mock().force(
        "GET",
        &format!("{REPO}/issues/2/dependencies/blocked_by"),
        1,
        503,
    );
    let ev = w.events();
    assert!(
        removed(&ev).is_empty() && upserts(&ev).is_empty(),
        "{ev:#?}"
    );
    assert_eq!(codes(&ev), ["omitted"]);
    assert!(w.engine.last().contains_key(&2));
    // Recovered, unchanged: nothing.
    assert!(w.events().is_empty());
    // Failing twice in a row reports once.
    w.mock().force(
        "GET",
        &format!("{REPO}/issues/2/dependencies/blocked_by"),
        0,
        503,
    );
    assert_eq!(codes(&w.events()), ["omitted"]);
    assert!(w.events().is_empty());
}

// --- W6: no snapshot while anything is transiently omitted ---

#[test]
fn w6_transient_first_poll_defers_the_snapshot() {
    let mut m = four_open();
    m.force(
        "GET",
        &format!("{REPO}/issues/3/dependencies/blocked_by"),
        1,
        503,
    );
    let mut w = harness(m);
    let out = w.poll();
    assert!(out.committed);
    assert!(
        !out.events.iter().any(|e| matches!(e, Emit::Snapshot(_))),
        "{:#?}",
        out.events
    );
    assert_eq!(
        upserts(&out.events),
        s(&[("#1", "triage"), ("#2", "ready"), ("#4", "icebox")])
    );
    assert_eq!(codes(&out.events), ["omitted"]);
    assert!(!w.engine.snapshot_sent());
    let tickets = w.snapshot();
    assert_eq!(tickets.len(), 4);
}

// --- W7: primary, secondary and 429 limits ---

fn assert_rate_limit_cycle(w: &mut W, expect_until: u64) {
    let before = w.requests();
    let out = w.poll();
    assert!(!out.committed);
    let d = diags(&out.events);
    assert_eq!(d.len(), 1, "{:#?}", out.events);
    assert_eq!(
        (d[0].0, d[0].1.as_str()),
        (DiagnosticLevel::Warn, "rate_limited")
    );
    assert!(
        d[0].2.contains(&format!("paused until {expect_until}")),
        "{}",
        d[0].2
    );
    assert!(d[0].2.contains("resumes automatically"));
    let wait = (expect_until - (T0 + w.clock_offset())).max(30);
    assert_eq!(out.next_delay, Duration::from_secs(wait), "until - now");
    assert_eq!(
        w.requests(),
        before + 1,
        "the poll stops at the limited request"
    );
    // The shared transition queue is drained every poll.
    assert!(
        w.ctx
            .client
            .as_ref()
            .unwrap()
            .take_rate_limit_transitions()
            .is_empty()
    );

    // Inside the window: no HTTP, no events.
    w.clock.advance(Duration::from_secs(1));
    let out = w.poll();
    assert!(out.events.is_empty(), "{:#?}", out.events);
    assert_eq!(w.requests(), before + 1);

    // After it: cleared, and polling resumes.
    w.clock
        .set(std::time::UNIX_EPOCH + Duration::from_secs(expect_until + 1));
    let out = w.poll();
    assert!(out.committed);
    assert_eq!(codes(&out.events), ["rate_limit_cleared"]);
    assert_eq!(diags(&out.events)[0].0, DiagnosticLevel::Info);
    assert!(w.requests() > before + 1);
    assert!(w.poll().events.is_empty());
}

impl W {
    fn clock_offset(&self) -> u64 {
        use ab_github::Clock;
        self.clock
            .now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - T0
    }
}

#[test]
fn w7_rate_limits_pause_report_and_resume() {
    let mut w = harness(four_open());
    w.snapshot();
    let listing = format!("{REPO}/issues");

    // Primary: 403 + remaining 0 + reset.
    w.mock().force_reply(
        "GET",
        &listing,
        1,
        403,
        vec![
            ("x-ratelimit-remaining".into(), "0".into()),
            ("x-ratelimit-limit".into(), "5000".into()),
            ("x-ratelimit-reset".into(), (T0 + 120).to_string()),
        ],
        json!({"message": "API rate limit exceeded"}),
    );
    w.mock().forced.last_mut().unwrap().exact = true;
    assert_rate_limit_cycle(&mut w, T0 + 120);

    // Secondary: 403 body + Retry-After.
    let now = T0 + w.clock_offset();
    w.mock().force_reply(
        "GET",
        &listing,
        1,
        403,
        vec![("retry-after".into(), "60".into())],
        json!({"message": "You have exceeded a secondary rate limit."}),
    );
    w.mock().forced.last_mut().unwrap().exact = true;
    assert_rate_limit_cycle(&mut w, now + 60);

    // 429 + Retry-After.
    let now = T0 + w.clock_offset();
    w.mock().force_reply(
        "GET",
        &listing,
        1,
        429,
        vec![("retry-after".into(), "45".into())],
        json!({"message": "too many"}),
    );
    w.mock().forced.last_mut().unwrap().exact = true;
    assert_rate_limit_cycle(&mut w, now + 45);
}

#[test]
fn w7b_preemptive_zero_remaining_on_a_200_pauses_until_the_reset() {
    let mut w = harness(four_open());
    w.snapshot();
    w.mock().issue_mut(1).labels.push("bug".into());
    // The listing succeeds but reports the quota exhausted.
    w.mock().force_reply(
        "GET",
        &format!("{REPO}/issues"),
        1,
        200,
        vec![
            ("x-ratelimit-remaining".into(), "0".into()),
            ("x-ratelimit-reset".into(), (T0 + 600).to_string()),
        ],
        json!([]),
    );
    w.mock().forced.last_mut().unwrap().exact = true;
    let out = w.poll();
    // The 200 itself arms the cooldown; the poll's next exchange (a detail
    // read for the issues missing from the forced empty listing) is refused
    // locally, so the poll aborts with nothing applied.
    assert_eq!(codes(&out.events), ["rate_limited"]);
    assert_eq!(out.next_delay, Duration::from_secs(600));
    assert_eq!(w.engine.last().len(), 4, "the aborted poll changed nothing");
}

// --- W9: the reopen memo ---

#[test]
fn w9_fresh_reopen_is_checked_once_then_memoized() {
    let mut m = MockRepo::new();
    let n = fresh_reopened(&mut m);
    let mut w = harness(m);
    let tickets = w.snapshot();
    assert_eq!(tickets[0].status, "ready");
    assert_eq!(w.mock().timeline_graphql_calls(), 1);
    assert!(w.engine.reopen_memo().contains_key(&n));
    let before = w.mock().log.len();
    for _ in 0..3 {
        assert!(w.events().is_empty());
    }
    let m = w.mock();
    assert_eq!(m.timeline_graphql_calls(), 1, "idle polls never re-check");
    let details: Vec<_> = m.log[before..]
        .iter()
        .filter(|l| l.path == format!("{REPO}/issues/{n}"))
        .collect();
    assert_eq!(details.len(), 3);
    assert!(details.iter().all(|l| l.status == 304));
}

#[test]
fn w9b_detail_etag_change_with_identical_listing_fields_rechecks() {
    let mut m = MockRepo::new();
    let n = fresh_reopened(&mut m);
    let mut w = harness(m);
    w.snapshot();
    {
        let mut m = w.mock();
        // A reopen after the label, with the listed fields unchanged.
        m.issue_mut(n).timeline.push(Ev::Reopened);
        m.bump_etag(&format!("{REPO}/issues/{n}"));
    }
    let ev = w.events();
    assert_eq!(w.mock().timeline_graphql_calls(), 2);
    assert_eq!(upserts(&ev), s(&[("#1", "triage")]), "healed: {ev:#?}");
    assert_eq!(w.mock().writes().len(), 1, "one heal PATCH");
    assert!(!w.engine.reopen_memo().contains_key(&n));
}

#[test]
fn w9c_undecidable_is_never_memoized_and_repair_upserts() {
    let mut m = MockRepo::new();
    let n = fresh_reopened(&mut m);
    let mut w = harness(m);
    w.snapshot();
    {
        let mut m = w.mock();
        m.issue_mut(n).timeline.clear();
        m.bump_etag(&format!("{REPO}/issues/{n}"));
    }
    let ev = w.events();
    assert_eq!(removed(&ev), s(&[("#1", "quarantined")]));
    assert_eq!(codes(&ev), ["reopen_undecidable"]);
    assert!(w.engine.reopen_memo().is_empty());
    for calls in 3..6 {
        assert!(w.events().is_empty());
        assert_eq!(
            w.mock().timeline_graphql_calls(),
            calls,
            "re-checked every poll"
        );
    }
    // Repaired history, issue unchanged.
    w.mock().issue_mut(n).timeline = vec![Ev::Labeled("autobuild:ready".into())];
    let ev = w.events();
    assert_eq!(upserts(&ev), s(&[("#1", "ready")]));
    assert!(w.engine.reopen_memo().contains_key(&n));
}

#[test]
fn w9d_detail_without_a_validator_is_never_memoized() {
    let mut m = MockRepo::new();
    let n = fresh_reopened(&mut m);
    m.no_etag.push(format!("{REPO}/issues/{n}"));
    let mut w = harness(m);
    w.snapshot();
    assert!(w.engine.reopen_memo().is_empty());
    for calls in 2..5 {
        assert!(w.events().is_empty());
        assert_eq!(w.mock().timeline_graphql_calls(), calls);
    }
}

// --- W10: a blocker closing flips `blockers_resolved` ---

#[test]
fn w10_blocker_closing_upserts_the_dependent() {
    let mut m = MockRepo::new();
    let blocker = m.add_open("blocker", &[]);
    let dep = m.add_open("dependent", &["autobuild:ready"]);
    m.add_blocker_edge(dep, local(blocker));
    let mut w = harness(m);
    let tickets = w.snapshot();
    assert!(!tickets[1].blockers_resolved);
    {
        let mut m = w.mock();
        let i = m.issue_mut(blocker);
        i.state = "closed".into();
        i.state_reason = Some("completed".into());
    }
    let ev = w.events();
    assert_eq!(upserts(&ev), s(&[("#2", "ready"), ("#1", "done")]));
    match &ev[0] {
        Emit::Upsert(t) => {
            assert!(t.blockers_resolved);
            assert_eq!(t.blocked_by, ["#1"]);
        }
        other => panic!("{other:?}"),
    }
}

/// A one-shot list (GraphQL, inline blockers in GitHub's GraphQL order) and
/// a watch poll (REST, per-issue blocker reads in REST order) project the
/// same canonical `blocked_by` / `unresolved_blockers`, so alternating them
/// never rewrites the mirror.
#[test]
fn w10b_list_and_watch_agree_on_blocker_order() {
    let mut m = MockRepo::new();
    let b1 = m.add_open("b1", &[]); // 1
    let b2 = m.add_closed("b2", Some("completed"), &[]); // 2
    let b3 = m.add_closed("b3", Some("not_planned"), &[]); // 3
    let dep = m.add_open("dependent", &["autobuild:ready"]); // 4
    let f = m.add_foreign("Other/Repo", 5, "foreign", "open", None);
    // Edges added out of number order, foreign in the middle.
    for k in [local(b3), f, local(b1), local(b2)] {
        m.add_blocker_edge(dep, k);
    }
    let mut w = harness(m);
    let listed = w
        .ctx
        .list(TicketListParams::default())
        .unwrap()
        .tickets
        .into_iter()
        .find(|t| t.id == "#4")
        .unwrap();
    assert_eq!(listed.blocked_by, ["#1", "#2", "#3", "Other/Repo#5"]);
    assert_eq!(listed.unresolved_blockers, ["#1", "#3", "Other/Repo#5"]);
    assert_eq!(w.mock().issue_list_graphql_calls(), 1);
    assert!(
        w.mock()
            .requests("GET", "/dependencies/blocked_by")
            .is_empty(),
        "inline blockers"
    );

    let snap = w.snapshot();
    let watched = snap.iter().find(|t| t.id == "#4").unwrap();
    assert_eq!(watched, &listed, "same projection from both sources");
    assert_eq!(
        w.mock()
            .requests("GET", "/issues/4/dependencies/blocked_by")
            .len(),
        1
    );
    // A further poll sees nothing new.
    assert!(w.events().is_empty());
}

// --- W11: the cache is swept; aborted polls evict nothing ---

#[test]
fn w11_sweep_evicts_departed_issues_and_aborts_evict_nothing() {
    let mut w = harness(four_open());
    w.snapshot();
    assert_eq!(w.engine.etags().len(), 5, "listing + 4 dependency lists");
    w.mock().issues.remove(&3);
    let ev = w.events();
    assert_eq!(removed(&ev), s(&[("#3", "deleted")]));
    assert_eq!(w.engine.etags().len(), 4);

    w.mock()
        .force_exact("GET", &format!("{REPO}/issues"), 1, 502);
    let out = w.poll();
    assert!(!out.committed);
    assert_eq!(codes(&out.events), ["poll_failed"]);
    assert_eq!(w.engine.etags().len(), 4, "an aborted poll never sweeps");
    let out = w.poll();
    assert!(out.committed && out.events.is_empty(), "{out:?}");
    assert_eq!(w.engine.etags().len(), 4);
}

#[test]
fn w11b_poll_failures_are_deduplicated_until_a_poll_commits() {
    let mut w = harness(four_open());
    w.snapshot();
    w.mock()
        .force_exact("GET", &format!("{REPO}/issues"), 0, 502);
    let first = w.poll();
    assert_eq!(codes(&first.events), ["poll_failed"]);
    assert_eq!(diags(&first.events)[0].0, DiagnosticLevel::Warn);
    assert!(w.poll().events.is_empty());
    w.mock().forced.clear();
    assert!(w.poll().events.is_empty());
    w.mock()
        .force_exact("GET", &format!("{REPO}/issues"), 0, 502);
    assert_eq!(codes(&w.poll().events), ["poll_failed"]);
}

// --- W12: late failures never advance state ---

#[test]
fn w12_late_rate_limit_discards_the_whole_poll() {
    let mut m = MockRepo::new();
    for i in 1..=5 {
        m.add_open(&format!("t{i}"), &["autobuild:ready"]);
    }
    let mut w = harness(m);
    w.snapshot();
    let last_before = w.engine.last().clone();
    {
        let mut m = w.mock();
        m.issue_mut(1).labels.push("bug".into());
        m.issue_mut(2).title = "renamed".into();
        for n in 3..=5 {
            let i = m.issue_mut(n);
            i.state = "closed".into();
            i.state_reason = Some("completed".into());
        }
        // The third disappearance's detail read is rate limited.
        m.force_reply(
            "GET",
            &format!("{REPO}/issues/5"),
            1,
            429,
            vec![("retry-after".into(), "10".into())],
            json!({"message": "slow down"}),
        );
        m.forced.last_mut().unwrap().exact = true;
    }
    let out = w.poll();
    assert!(!out.committed);
    assert_eq!(codes(&out.events), ["rate_limited"], "{:#?}", out.events);
    assert_eq!(w.engine.last(), &last_before);

    w.clock.advance(Duration::from_secs(11));
    let out = w.poll();
    assert!(out.committed);
    assert_eq!(codes(&out.events), ["rate_limit_cleared"]);
    assert_eq!(
        upserts(&out.events),
        s(&[
            ("#1", "ready"),
            ("#2", "ready"),
            ("#3", "done"),
            ("#4", "done"),
            ("#5", "done")
        ])
    );
    assert!(w.events().is_empty(), "each change is emitted exactly once");
}

#[test]
fn w12b_closed_detail_hydration_failure_carries_forward() {
    let mut m = MockRepo::new();
    let a = m.add_open("a", &["autobuild:ready"]);
    let b = m.add_open("b", &["autobuild:ready"]);
    m.add_blocker_edge(b, local(a));
    let mut w = harness(m);
    w.snapshot();
    {
        let mut m = w.mock();
        m.issue_mut(a).labels.push("bug".into());
        let i = m.issue_mut(b);
        i.state = "closed".into();
        i.state_reason = Some("completed".into());
        // The closed issue has a blocker edge, so hydration reads it: 503.
        m.force(
            "GET",
            &format!("{REPO}/issues/{b}/dependencies/blocked_by"),
            1,
            503,
        );
    }
    let ev = w.events();
    assert_eq!(upserts(&ev), s(&[("#1", "ready")]), "{ev:#?}");
    assert_eq!(codes(&ev), ["omitted"]);
    assert!(removed(&ev).is_empty());
    assert_eq!(w.engine.last()[&b].status, "ready", "carried forward");
    let ev = w.events();
    assert_eq!(upserts(&ev), s(&[("#2", "done")]));
}

#[test]
fn w12c_reopen_timeline_auth_failure_discards_the_whole_poll() {
    let mut m = MockRepo::new();
    let a = m.add_open("a", &["autobuild:ready"]);
    let n = fresh_reopened(&mut m);
    let mut w = harness(m);
    w.snapshot();
    let last_before = w.engine.last().clone();
    let memo_before = w.engine.reopen_memo().clone();
    assert!(memo_before.contains_key(&n));
    {
        let mut m = w.mock();
        m.issue_mut(a).labels.push("bug".into());
        // A new issue revision forces a timeline re-check, which is denied.
        m.bump_etag(&format!("{REPO}/issues/{n}"));
        m.force("POST", "/graphql", 1, 403);
    }
    let out = w.poll();
    assert!(!out.committed, "{out:?}");
    assert!(upserts(&out.events).is_empty(), "{:#?}", out.events);
    assert!(removed(&out.events).is_empty(), "{:#?}", out.events);
    let d = diags(&out.events);
    assert_eq!(d.len(), 1, "{d:#?}");
    assert_eq!(
        (d[0].0, d[0].1.as_str()),
        (DiagnosticLevel::Error, "poll_failed")
    );
    assert_eq!(w.engine.last(), &last_before);
    assert_eq!(w.engine.reopen_memo(), &memo_before);
    assert!(w.engine.snapshot_sent());
    assert_eq!(w.mock().timeline_graphql_calls(), 2);

    // The next poll re-checks (Fresh) and commits the pending change once.
    let out = w.poll();
    assert!(out.committed);
    assert_eq!(
        upserts(&out.events),
        s(&[("#1", "ready")]),
        "{:#?}",
        out.events
    );
    assert_eq!(out.events.len(), 1, "{:#?}", out.events);
    assert_eq!(w.mock().timeline_graphql_calls(), 3);
    assert_ne!(
        w.engine.reopen_memo(),
        &memo_before,
        "new validator memoized"
    );
    assert!(w.events().is_empty());
}

#[test]
fn reopen_timeline_auth_failure_still_omits_on_one_shot_list() {
    let mut m = MockRepo::new();
    m.add_open("a", &["autobuild:ready"]);
    fresh_reopened(&mut m);
    // GraphQL request 1 is the issue listing; 2 is the reopen timeline.
    m.force("POST", "/graphql", 2, 403);
    let w = harness(m);
    let r = w
        .ctx
        .list(TicketListParams::default())
        .expect("one-shot list omits the issue (tickets.md §5.2)");
    let ids: Vec<&str> = r.tickets.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["#1"]);
    assert!(
        r.diagnostics
            .iter()
            .any(|d| d.contains("#2") && d.contains("could not check reopen history")),
        "{:?}",
        r.diagnostics
    );
}

// --- W14: listed open, detail closed (the listing lags a closure) ---

/// Closes reopen candidate `n` upstream while the listing keeps showing it
/// open and reopened, so only its conditional detail read sees the closure.
fn close_behind_listing(w: &W, n: u64, reason: &str) {
    let mut m = w.mock();
    m.freeze_listing(n);
    let i = m.issue_mut(n);
    i.state = "closed".into();
    i.state_reason = Some(reason.into());
    i.labels.clear();
}

#[test]
fn w14_reopen_candidate_closed_behind_the_listing_upserts_terminal_once() {
    for (reason, status) in [("completed", "done"), ("not_planned", "closed")] {
        let mut m = MockRepo::new();
        let a = m.add_open("a", &["autobuild:ready"]);
        let n = fresh_reopened(&mut m);
        let mut w = harness(m);
        w.snapshot();
        w.mock().issue_mut(a).labels.push("bug".into());
        close_behind_listing(&w, n, reason);

        let out = w.poll();
        assert!(out.committed, "{out:?}");
        assert_eq!(
            upserts(&out.events),
            s(&[("#1", "ready"), ("#2", status)]),
            "{reason}: {:#?}",
            out.events
        );
        assert!(
            removed(&out.events).is_empty(),
            "{reason}: {:#?}",
            out.events
        );
        assert!(codes(&out.events).is_empty(), "{reason}: {:#?}", out.events);
        assert!(
            !w.engine.last().contains_key(&n),
            "dropped from the open projection"
        );
        assert!(w.mock().writes().is_empty(), "{reason}: nothing healed");

        // Still listed open: exactly one terminal upsert, nothing more.
        assert!(w.events().is_empty(), "{reason}");
        w.mock().listing_frozen.clear();
        assert!(w.events().is_empty(), "{reason}");
        assert_eq!(
            w.mock().timeline_graphql_calls(),
            1,
            "{reason}: closed details skip the timeline"
        );
    }
}

#[test]
fn w14b_closed_behind_the_listing_hydration_failure_carries_forward() {
    let mut m = MockRepo::new();
    let blocker = m.add_open("blocker", &[]);
    let n = fresh_reopened(&mut m);
    m.add_blocker_edge(n, local(blocker));
    let mut w = harness(m);
    w.snapshot();
    let before = w.engine.last()[&n].clone();
    close_behind_listing(&w, n, "completed");
    // The closed issue's hydration reads its blocker list: 503 once.
    w.mock().force(
        "GET",
        &format!("{REPO}/issues/{n}/dependencies/blocked_by"),
        1,
        503,
    );
    let out = w.poll();
    assert!(out.committed, "{out:?}");
    assert!(upserts(&out.events).is_empty(), "{:#?}", out.events);
    assert!(removed(&out.events).is_empty(), "{:#?}", out.events);
    assert_eq!(codes(&out.events), ["omitted"]);
    assert_eq!(w.engine.last()[&n], before, "carried forward");

    let ev = w.events();
    assert_eq!(upserts(&ev), s(&[("#2", "done")]), "{ev:#?}");
    assert!(removed(&ev).is_empty());
    assert!(!w.engine.last().contains_key(&n));
    assert!(w.events().is_empty());
}

// --- W13: generation-private memo under interleaved engines ---

type Job = Box<dyn FnOnce() + Send>;

#[test]
fn w13_a_late_old_engine_write_never_reaches_the_new_engine() {
    let mut m = MockRepo::new();
    let n = fresh_reopened(&mut m);
    let mock = shared(m);
    let (ctx, _clock, _transport) = ctx_for(&mock, json!({}));
    let detail = format!("{REPO}/issues/{n}");
    let tag_a = lock(&mock).issue_etag(n);

    // Engine 2 runs its full first poll inside engine 1's timeline request,
    // after the detail revision changes (A -> B).
    let engine2 = Arc::new(Mutex::new(WatchEngine::new()));
    let job: Arc<Mutex<Option<Job>>> = Arc::new(Mutex::new(None));
    {
        let (ctx, engine2, mock2, detail) =
            (ctx.clone(), engine2.clone(), mock.clone(), detail.clone());
        *job.lock().unwrap() = Some(Box::new(move || {
            lock(&mock2).bump_etag(&detail);
            let out = engine2.lock().unwrap().poll_once(&ctx, &|| false);
            assert!(matches!(out.events.as_slice(), [Emit::Snapshot(_)]));
        }));
    }
    let slot = job.clone();
    lock(&mock).add_hook(move |method, path| {
        if method == "POST" && path == "/graphql" {
            let job = slot.lock().unwrap().take();
            if let Some(job) = job {
                job();
            }
        }
    });

    let mut engine1 = WatchEngine::new();
    let out = engine1.poll_once(&ctx, &|| false);
    assert!(matches!(out.events.as_slice(), [Emit::Snapshot(_)]));
    assert!(
        job.lock().unwrap().is_none(),
        "engine 2 ran inside engine 1"
    );
    let tag_b = lock(&mock).issue_etag(n);
    assert_ne!(tag_a, tag_b);

    // Engine 1 memoized A in its own map; engine 2 keeps B.
    assert_eq!(engine1.reopen_memo().get(&n), Some(&tag_a));
    assert_eq!(engine2.lock().unwrap().reopen_memo().get(&n), Some(&tag_b));

    // Engine 2's next idle poll: detail 304 against B, no GraphQL.
    let graphql = lock(&mock).timeline_graphql_calls();
    assert_eq!(graphql, 2);
    let before = lock(&mock).log.len();
    let out = engine2.lock().unwrap().poll_once(&ctx, &|| false);
    assert!(out.events.is_empty(), "{:#?}", out.events);
    let m = lock(&mock);
    assert_eq!(m.timeline_graphql_calls(), 2);
    let d: Vec<_> = m.log[before..]
        .iter()
        .filter(|l| l.path == detail)
        .collect();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].status, 304);
    assert_eq!(d[0].if_none_match.as_deref(), Some(tag_b.as_str()));
}

// --- cancellation and snapshot size ---

#[test]
fn cancelled_poll_sends_nothing_and_changes_nothing() {
    let mut w = harness(four_open());
    w.snapshot();
    w.mock().issue_mut(1).labels.push("bug".into());
    let before = w.requests();
    let out = w.engine.poll_once(&w.ctx, &|| true);
    assert_eq!(out.events, []);
    assert!(!out.committed);
    assert_eq!(w.requests(), before, "no HTTP once cancelled");
    assert_eq!(upserts(&w.events()), s(&[("#1", "triage")]));
}

#[test]
fn cancellation_mid_poll_stops_before_the_next_exchange() {
    let mut w = harness(four_open());
    w.snapshot();
    w.mock().issue_mut(1).labels.push("bug".into());
    let before = w.requests();
    // Allow exactly two exchanges (the listing and one dependency list).
    let budget = std::sync::atomic::AtomicUsize::new(2);
    let cancelled = || {
        budget
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |b| b.checked_sub(1),
            )
            .is_err()
    };
    let out = w.engine.poll_once(&w.ctx, &cancelled);
    assert_eq!(out.events, []);
    assert!(!out.committed);
    assert_eq!(w.requests(), before + 2);
}

#[test]
fn oversized_snapshot_falls_back_to_upserts() {
    let mut w = harness(four_open());
    w.engine = WatchEngine::new().with_max_line(200);
    let out = w.poll();
    assert_eq!(codes(&out.events), ["snapshot_too_large"]);
    assert_eq!(upserts(&out.events).len(), 4);
    assert!(w.engine.snapshot_sent());
    w.mock().issues.remove(&2);
    assert_eq!(removed(&w.events()), s(&[("#2", "deleted")]));
}

#[test]
fn ready_unassigned_diag_is_reported_once() {
    let mut w = harness_with(four_open(), json!({"ready_assignee": "octocat"}));
    let out = w.poll();
    match out.events.as_slice() {
        [Emit::Snapshot(s)] => {
            assert_eq!(s.diagnostics.len(), 1, "{s:?}");
            assert!(s.diagnostics[0].contains("ready but unassigned"));
        }
        other => panic!("{other:#?}"),
    }
    assert!(w.events().is_empty());
    w.mock().assign(2, &["octocat"]);
    let ev = w.events();
    assert_eq!(upserts(&ev), s(&[("#2", "ready")]));
    assert!(diags(&ev).is_empty());
}
