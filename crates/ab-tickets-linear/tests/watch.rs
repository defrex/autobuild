//! The pure watch engine against the stateful mock (tickets.md §6.6).

mod support;

use std::cell::Cell;
use std::time::Duration;

use ab_ticket_protocol::{AdapterInitConfig, WireTicket};
use ab_tickets_linear::ops::Ctx;
use ab_tickets_linear::watch::{Emit, PollOutcome, WatchEngine, watch_code};
use serde_json::json;
use support::{H, base_config};

fn scoped() -> AdapterInitConfig {
    AdapterInitConfig {
        scope_label: Some("ab".into()),
        ..base_config()
    }
}

fn poll(e: &mut WatchEngine, ctx: &Ctx) -> PollOutcome {
    e.poll_once(ctx, &|| false)
}

/// Moves past the delta overlap window: advances time, touches `pad` (the
/// mark only advances on a newer `updatedAt`) and polls.
fn settle(h: &H, e: &mut WatchEngine, ctx: &Ctx, pad: &str) {
    h.advance(Duration::from_secs(60));
    h.mock.lock().issue_mut(pad).title.push('.');
    poll(e, ctx);
}

fn snapshot(o: &PollOutcome) -> Option<Vec<String>> {
    o.events.iter().find_map(|e| match e {
        Emit::Snapshot(s) => Some(s.tickets.iter().map(|t| t.id.clone()).collect()),
        _ => None,
    })
}

fn upserts(o: &PollOutcome) -> Vec<WireTicket> {
    o.events
        .iter()
        .filter_map(|e| match e {
            Emit::Upsert(t) => Some((**t).clone()),
            _ => None,
        })
        .collect()
}

fn upsert_ids(o: &PollOutcome) -> Vec<String> {
    upserts(o).into_iter().map(|t| t.id).collect()
}

fn removed(o: &PollOutcome) -> Vec<(String, String)> {
    o.events
        .iter()
        .filter_map(|e| match e {
            Emit::Removed { id, reason } => Some((id.clone(), reason.clone())),
            _ => None,
        })
        .collect()
}

fn diags(o: &PollOutcome) -> Vec<(String, String)> {
    o.events
        .iter()
        .filter_map(|e| match e {
            Emit::Diag(d) => Some((d.code.clone(), d.message.clone())),
            _ => None,
        })
        .collect()
}

fn codes(o: &PollOutcome) -> Vec<String> {
    diags(o).into_iter().map(|(c, _)| c).collect()
}

#[test]
fn snapshot_then_quiet_delta_polls() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        m.add("ENG", "open", "Todo", &[]);
        m.add("ENG", "done", "Done", &[]);
        m.add("OPS", "other", "Todo", &[]);
    }
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    let o = poll(&mut e, &ctx);
    assert!(o.full && o.committed);
    assert_eq!(snapshot(&o).unwrap(), ["ENG-1"]);
    assert_eq!(o.next_delay, Duration::from_secs(30));
    let date = h.mock.lock().now_ms;
    // The mark is the server's Date (second precision).
    assert_eq!(e.hwm(), Some(date - date % 1000));
    assert!(!e.next_is_full());
    let o = poll(&mut e, &ctx);
    assert!(!o.full && o.committed);
    assert!(o.events.is_empty(), "{o:?}");
    let since = h.mock.lock().last_vars("AbIssueDelta")["filter"]["updatedAt"]["gte"].clone();
    assert_eq!(
        since,
        json!(ab_tickets_linear::time::format_rfc3339_ms(
            e.hwm().unwrap() - 5_000
        ))
    );
}

#[test]
fn empty_first_listing_seeds_the_mark() {
    let h = H::new();
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    let o = poll(&mut e, &ctx);
    assert_eq!(snapshot(&o).unwrap(), Vec::<String>::new());
    assert!(e.hwm().is_some());
    assert!(!e.next_is_full());
}

#[test]
fn missing_date_header_keeps_full_polls() {
    let h = H::new();
    h.mock.lock().send_date = false;
    h.mock.lock().add("ENG", "open", "Todo", &[]);
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    assert!(snapshot(&poll(&mut e, &ctx)).is_some());
    assert_eq!(e.hwm(), None);
    for _ in 0..3 {
        let o = poll(&mut e, &ctx);
        assert!(o.full && o.events.is_empty(), "{o:?}");
    }
    assert_eq!(h.mock.lock().count("AbIssueDelta"), 0);
}

#[test]
fn transient_failures_keep_full_and_back_off() {
    let h = H::new();
    h.mock.lock().add("ENG", "open", "Todo", &[]);
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    for (n, want) in [(1, 60), (2, 120), (3, 240), (4, 300), (5, 300)] {
        h.mock.lock().force("AbIssueList", 502, json!({}), &[]);
        let o = poll(&mut e, &ctx);
        assert!(o.full && !o.committed);
        assert_eq!(o.next_delay, Duration::from_secs(want), "failure {n}");
        // The same failure is reported once.
        assert_eq!(codes(&o).len(), usize::from(n == 1), "{o:?}");
    }
    let o = poll(&mut e, &ctx);
    assert!(o.full && o.committed);
    assert_eq!(snapshot(&o).unwrap(), ["ENG-1"]);
    assert_eq!(o.next_delay, Duration::from_secs(30));
}

#[test]
fn auth_failures_are_error_diagnostics() {
    let mut h = H::new();
    h.env.insert("LINEAR_API_KEY".into(), "wrong".into());
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    let o = poll(&mut e, &ctx);
    let Emit::Diag(d) = &o.events[0] else {
        panic!("{o:?}")
    };
    assert_eq!(d.code, watch_code::POLL_FAILED);
    assert_eq!(d.level, ab_ticket_protocol::DiagnosticLevel::Error);
    assert!(!e.snapshot_sent());
}

#[test]
fn omitted_relations_hold_back_the_snapshot() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        let names: Vec<String> = (0..21).map(|i| format!("l{i}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        m.add("ENG", "many labels", "Todo", &refs);
        m.add("ENG", "plain", "Todo", &[]);
        m.force("AbIssueLabels", 502, json!({}), &[]);
    }
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    let o = poll(&mut e, &ctx);
    assert!(snapshot(&o).is_none(), "{o:?}");
    assert!(codes(&o).contains(&"omitted".to_string()), "{o:?}");
    assert!(e.next_is_full());
    let o = poll(&mut e, &ctx);
    assert_eq!(snapshot(&o).unwrap(), ["ENG-1", "ENG-2"]);
}

#[test]
fn delta_polls_upsert_changes_and_new_issues() {
    let h = H::new();
    h.mock.lock().add("ENG", "open", "Todo", &[]);
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    poll(&mut e, &ctx);
    {
        let mut m = h.mock.lock();
        m.issue_mut("ENG-1").title = "renamed".into();
        m.add("ENG", "new", "Triage", &[]);
        m.add("OPS", "elsewhere", "Todo", &[]);
    }
    let o = poll(&mut e, &ctx);
    assert!(!o.full);
    assert_eq!(upsert_ids(&o), ["ENG-1", "ENG-2"]);
    assert_eq!(upserts(&o)[0].title, "renamed");
    // The overlap re-reads the same issues without re-emitting them.
    let o = poll(&mut e, &ctx);
    assert!(o.events.is_empty(), "{o:?}");
    assert!(e.hwm().unwrap() >= h.mock.lock().issue("ENG-2").updated_ms);
}

#[test]
fn blocker_resolution_flips_within_one_delta_poll() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        m.add("ENG", "blocked", "Todo", &[]);
        m.add("ENG", "blocker", "Todo", &[]);
        m.block("ENG-2", "ENG-1");
        m.add("ENG", "node", "Todo", &["node"]);
        m.add("ENG", "child", "Todo", &[]);
        m.set_parent("ENG-4", Some("ENG-3"));
    }
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    poll(&mut e, &ctx);
    assert!(
        !e.last()
            .values()
            .find(|t| t.id == "ENG-1")
            .unwrap()
            .blockers_resolved
    );
    // Move past the overlap window so ENG-1 is not itself a delta hit.
    settle(&h, &mut e, &ctx, "ENG-3");
    h.mock.lock().set_state("ENG-2", "Done");
    let reads = h.mock.lock().count("AbIssue");
    let o = poll(&mut e, &ctx);
    assert!(!o.full);
    // ENG-1 is not in the delta listing: it is re-read as a dependent (as
    // is ENG-4, whose parent ENG-3 is still inside the overlap window).
    assert_eq!(
        h.mock.lock().count("AbIssue"),
        reads + 2,
        "dependents are re-read"
    );
    let mut up = upserts(&o);
    up.sort_by(|a, b| a.id.cmp(&b.id));
    let ids: Vec<&str> = up.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["ENG-1", "ENG-2"], "{o:?}");
    assert_eq!(up[1].status, "done");
    assert!(up[0].blockers_resolved);
    assert!(!e.last().values().any(|t| t.id == "ENG-2"));
    // A demoted parent re-reads its children (parent_id clears).
    settle(&h, &mut e, &ctx, "ENG-2");
    h.mock.lock().remove_label("ENG-3", "node");
    let reads = h.mock.lock().count("AbIssue");
    let o = poll(&mut e, &ctx);
    let up = upserts(&o);
    let child = up.iter().find(|t| t.id == "ENG-4").expect("child re-read");
    assert_eq!(child.parent_id, None);
    assert!(
        h.mock.lock().count("AbIssue") > reads,
        "the child is re-read"
    );
}

#[test]
fn delta_polls_see_archiving_trashing_and_scope_loss() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        for t in ["a", "b", "c", "d"] {
            m.add("ENG", t, "Todo", &["ab"]);
        }
    }
    let ctx = h.ctx_with(scoped());
    let mut e = WatchEngine::new();
    poll(&mut e, &ctx);
    {
        let mut m = h.mock.lock();
        m.issue_mut("ENG-1").archived = true;
        m.issue_mut("ENG-2").trashed = true;
        m.remove_label("ENG-3", "ab");
        m.set_state("ENG-4", "Canceled");
    }
    let o = poll(&mut e, &ctx);
    assert!(!o.full);
    assert_eq!(
        removed(&o),
        [
            ("ENG-1".to_string(), "archived".to_string()),
            ("ENG-2".to_string(), "deleted".to_string()),
            ("ENG-3".to_string(), "out_of_scope".to_string()),
        ]
    );
    assert_eq!(upsert_ids(&o), ["ENG-4"]);
    assert_eq!(upserts(&o)[0].status, "closed");
    assert!(e.last().is_empty());
}

#[test]
fn full_reconcile_classifies_departures_in_order() {
    let h = H::new();
    // Without a Date header every poll is a full reconcile.
    h.mock.lock().send_date = false;
    {
        let mut m = h.mock.lock();
        for t in [
            "trashed+moved",
            "archived",
            "moved",
            "unscoped",
            "completed",
            "gone",
            "unscoped+done",
            "moved+unscoped",
            "still open",
        ] {
            m.add("ENG", t, "Todo", &["ab"]);
        }
    }
    let ctx = h.ctx_with(scoped());
    let mut e = WatchEngine::new();
    assert_eq!(snapshot(&poll(&mut e, &ctx)).unwrap().len(), 9);
    {
        let mut m = h.mock.lock();
        m.move_team("ENG-1", "OPS");
        m.issue_mut("OPS-1").trashed = true;
        m.issue_mut("ENG-2").archived = true;
        m.move_team("ENG-3", "OPS");
        m.remove_label("ENG-4", "ab");
        m.set_state("ENG-5", "Done");
        let gone = m.issue("ENG-6").id.clone();
        m.issues.retain(|i| i.id != gone);
        m.remove_label("ENG-7", "ab");
        m.set_state("ENG-7", "Done");
        m.remove_label("ENG-8", "ab");
        m.move_team("ENG-8", "OPS");
    }
    let o = poll(&mut e, &ctx);
    assert!(o.full);
    let mut r = removed(&o);
    r.sort();
    let want: Vec<(String, String)> = [
        ("ENG-1", "deleted"),
        ("ENG-2", "archived"),
        ("ENG-3", "transferred"),
        ("ENG-4", "out_of_scope"),
        ("ENG-6", "deleted"),
        ("ENG-7", "out_of_scope"),
        ("ENG-8", "transferred"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    assert_eq!(r, want);
    assert_eq!(upsert_ids(&o), ["ENG-5"]);
    let left: Vec<&str> = e.last().values().map(|t| t.id.as_str()).collect();
    assert_eq!(left, ["ENG-9"]);
    let o = poll(&mut e, &ctx);
    assert!(o.events.is_empty(), "{o:?}");
}

#[test]
fn archived_open_issue_does_not_flip_flop() {
    let h = H::new();
    h.mock.lock().add("ENG", "a", "Todo", &[]);
    h.mock.lock().add("ENG", "b", "Todo", &[]);
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    poll(&mut e, &ctx);
    h.mock.lock().issue_mut("ENG-1").archived = true;
    let mut removals = 0;
    let mut fulls = 0;
    for _ in 0..12 {
        let o = poll(&mut e, &ctx);
        fulls += usize::from(o.full);
        removals += removed(&o).len();
        assert!(upserts(&o).is_empty(), "{o:?}");
        h.advance(Duration::from_secs(2));
    }
    assert_eq!(removals, 1);
    assert!(fulls >= 1, "the cycle includes a full reconcile");
}

#[test]
fn every_tenth_poll_is_a_full_reconcile() {
    let h = H::new();
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    let kinds: Vec<bool> = (0..21).map(|_| poll(&mut e, &ctx).full).collect();
    let fulls: Vec<usize> = kinds
        .iter()
        .enumerate()
        .filter(|(_, f)| **f)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(fulls, [0, 10, 20]);
}

#[test]
fn rate_limits_pause_and_resume_with_edge_diagnostics() {
    let h = H::new();
    h.mock.lock().add("ENG", "a", "Todo", &[]);
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    poll(&mut e, &ctx);
    h.mock.lock().issue_mut("ENG-1").title = "changed".into();
    let reset = h.mock.lock().now_ms + 90_000;
    h.mock.lock().force_rate_limit("AbIssueDelta", reset);
    let o = poll(&mut e, &ctx);
    assert!(!o.committed);
    assert_eq!(codes(&o), [watch_code::RATE_LIMITED]);
    assert!(o.next_delay >= Duration::from_secs(89), "{o:?}");
    // Paused: no requests, no repeated diagnostics.
    let n = h.mock.lock().log.len();
    let o = poll(&mut e, &ctx);
    assert!(o.events.is_empty(), "{o:?}");
    assert_eq!(h.mock.lock().log.len(), n);
    // (The mock's clock runs ahead of the adapter's by its write ticks.)
    h.advance(Duration::from_secs(120));
    let o = poll(&mut e, &ctx);
    assert_eq!(codes(&o), [watch_code::RATE_LIMIT_CLEARED]);
    assert_eq!(upsert_ids(&o), ["ENG-1"]);
    assert_eq!(
        o.next_delay,
        Duration::from_secs(30),
        "rate limits are not failures"
    );
}

#[test]
fn a_rate_limit_mid_poll_discards_the_draft() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        m.add("ENG", "blocked", "Todo", &[]);
        m.add("ENG", "blocker", "Todo", &[]);
        m.block("ENG-2", "ENG-1");
        m.add("ENG", "pad", "Todo", &[]);
    }
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    poll(&mut e, &ctx);
    settle(&h, &mut e, &ctx, "ENG-3");
    h.mock.lock().set_state("ENG-2", "Done");
    // The dependent re-read is rate limited after the delta listing.
    let reset = h.mock.lock().now_ms + 10_000;
    h.mock.lock().force_rate_limit("AbIssue", reset);
    let o = poll(&mut e, &ctx);
    assert!(!o.committed);
    assert!(upserts(&o).is_empty(), "{o:?}");
    assert_eq!(e.last().len(), 3);
    h.advance(Duration::from_secs(60));
    let o = poll(&mut e, &ctx);
    let mut ids = upsert_ids(&o);
    ids.sort();
    assert_eq!(ids, ["ENG-1", "ENG-2"]);
}

#[test]
fn cancellation_mid_poll_emits_nothing() {
    let h = H::new();
    h.mock.lock().add("ENG", "a", "Todo", &[]);
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    let calls = Cell::new(0);
    let o = e.poll_once(&ctx, &|| {
        calls.set(calls.get() + 1);
        calls.get() > 2
    });
    assert!(o.events.is_empty() && !o.committed, "{o:?}");
    assert!(!e.snapshot_sent());
    assert!(snapshot(&poll(&mut e, &ctx)).is_some());
}

#[test]
fn ready_unassigned_is_computed_over_the_whole_projection() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        m.add("ENG", "unassigned", "Todo", &[]);
        m.add("ENG", "other", "Todo", &[]);
        m.assign("ENG-2", Some("bob"));
    }
    let ctx = h.ctx_with(AdapterInitConfig {
        ready_assignee: Some("bob".into()),
        ..base_config()
    });
    let mut e = WatchEngine::new();
    let o = poll(&mut e, &ctx);
    let Some(Emit::Snapshot(s)) = o.events.first() else {
        panic!("{o:?}")
    };
    assert_eq!(s.diagnostics.len(), 1);
    assert!(s.diagnostics[0].contains("ENG-1"));
    // A delta touching only another issue keeps the diagnostic active.
    h.mock.lock().issue_mut("ENG-2").title = "x".into();
    let o = poll(&mut e, &ctx);
    assert!(diags(&o).is_empty(), "{o:?}");
    // A new unassigned ready issue adds only its own diagnostic.
    h.mock.lock().add("ENG", "new", "Todo", &[]);
    let o = poll(&mut e, &ctx);
    let d = diags(&o);
    assert_eq!(d.len(), 1, "{o:?}");
    assert!(d[0].1.contains("ENG-3"));
    // Assigning clears it; unassigning re-reports it.
    h.mock.lock().assign("ENG-1", Some("bob"));
    assert!(diags(&poll(&mut e, &ctx)).is_empty());
    h.mock.lock().assign("ENG-1", None);
    let d = diags(&poll(&mut e, &ctx));
    assert_eq!(d.len(), 1);
    assert!(d[0].1.contains("ENG-1"));
}

#[test]
fn oversized_snapshots_fall_back_to_upserts() {
    let h = H::new();
    for i in 0..5 {
        h.mock.lock().add("ENG", &format!("t{i}"), "Todo", &[]);
    }
    let ctx = h.ctx();
    let mut e = WatchEngine::new().with_max_line(500);
    let o = poll(&mut e, &ctx);
    assert!(snapshot(&o).is_none());
    assert_eq!(codes(&o), [watch_code::SNAPSHOT_TOO_LARGE]);
    assert_eq!(
        upsert_ids(&o),
        ["ENG-1", "ENG-2", "ENG-3", "ENG-4", "ENG-5"]
    );
    assert!(e.snapshot_sent());
}

#[test]
fn listings_page_and_stay_within_budget() {
    let h = H::new();
    for i in 0..60 {
        h.mock.lock().add("ENG", &format!("t{i}"), "Todo", &[]);
    }
    let ctx = h.ctx();
    let mut e = WatchEngine::new();
    assert_eq!(snapshot(&poll(&mut e, &ctx)).unwrap().len(), 60);
    let m = h.mock.lock();
    assert_eq!(m.count("AbIssueList"), 3);
    assert!(
        m.log
            .iter()
            .all(|l| l.cost <= ab_tickets_linear::complexity::BUDGET)
    );
}

/// 24 filler labels and then the scope label `ab`, past the first
/// 20-label page.
fn scope_label_last() -> Vec<String> {
    let mut labels: Vec<String> = (0..24).map(|i| format!("l{i:02}")).collect();
    labels.push("ab".into());
    labels
}

#[test]
fn scope_label_past_the_first_label_page_is_projected_and_kept() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        let labels = scope_label_last();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        m.add("ENG", "many", "Todo", &refs);
    }
    let ctx = h.ctx_with(scoped());
    let mut e = WatchEngine::new();
    // Full poll: projected, with every non-scope label.
    let o = poll(&mut e, &ctx);
    assert_eq!(snapshot(&o).unwrap(), ["ENG-1"]);
    assert_eq!(e.last().values().next().unwrap().labels.len(), 24);
    // Delta poll: a change upserts it instead of removing it as out of scope.
    {
        let mut m = h.mock.lock();
        m.issue_mut("ENG-1").title = "renamed".into();
        let labels = scope_label_last();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        m.add("ENG", "new many", "Todo", &refs);
    }
    let o = poll(&mut e, &ctx);
    assert!(!o.full);
    assert!(removed(&o).is_empty(), "{o:?}");
    assert_eq!(upsert_ids(&o), ["ENG-1", "ENG-2"]);
    assert_eq!(upserts(&o)[0].title, "renamed");
    // Full reconcile: both stay listed, so neither is re-read as departed.
    let rereads = h.mock.lock().count("AbIssue");
    let o = loop {
        let o = poll(&mut e, &ctx);
        if o.full {
            break o;
        }
    };
    assert!(removed(&o).is_empty() && upserts(&o).is_empty(), "{o:?}");
    assert_eq!(h.mock.lock().count("AbIssue"), rereads);
    assert_eq!(e.last().len(), 2);
}

#[test]
fn delta_polls_drop_issues_whose_state_map_reads_closed() {
    let h = H::new();
    h.mock.lock().add("ENG", "open", "Todo", &[]);
    let cfg = AdapterInitConfig {
        adapter: json!({ "team_key": "ENG", "state_map": { "done": "In Review" } }),
        ..base_config()
    };
    let ctx = h.ctx_with(cfg);
    let mut e = WatchEngine::new();
    assert_eq!(snapshot(&poll(&mut e, &ctx)).unwrap(), ["ENG-1"]);
    h.mock.lock().set_state("ENG-1", "In Review");
    let o = poll(&mut e, &ctx);
    assert!(!o.full);
    assert_eq!(upsert_ids(&o), ["ENG-1"]);
    assert_eq!(upserts(&o)[0].status, "done");
    assert!(e.last().is_empty(), "a done ticket leaves the projection");
    // The full reconcile lists it (non-terminal type) but does not re-add it.
    let o = loop {
        let o = poll(&mut e, &ctx);
        if o.full {
            break o;
        }
    };
    assert!(upserts(&o).is_empty() && removed(&o).is_empty(), "{o:?}");
    assert!(e.last().is_empty());
}
