use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::thread;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use rusqlite::params;
use tempfile::TempDir;

use super::*;
use crate::board::CreateTicketOptions;

const LOCAL: TicketSourceScope = TicketSourceScope::Local;

fn temp_board() -> (TempDir, Board, PathBuf) {
    let dir = TempDir::new().expect("tempdir");
    let db = dir.path().join("board.db");
    let board = Board::open_and_init(&db).expect("open_and_init");
    (dir, board, db)
}

fn ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .unwrap()
        .with_timezone(&Utc)
}

fn secs(n: i64) -> ChronoDuration {
    ChronoDuration::seconds(n)
}

fn general_created(board: &Board) -> DateTime<Utc> {
    let ch = board.get_channel("general").unwrap().unwrap();
    ts(&ch.created_at)
}

fn set_general_created(board: &Board, raw: &str) {
    board
        .conn()
        .execute(
            "UPDATE channels SET created_at = ?1 WHERE id = 'general'",
            params![raw],
        )
        .unwrap();
}

fn insert_director_turn(board: &Board, id: &str, started_at: &str, ended_at: Option<&str>) {
    board
        .conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, ended_at, exit_code)
             VALUES (?1, 'director', NULL, 'claude', ?2, ?3, ?4)",
            params![id, started_at, ended_at, ended_at.map(|_| 1)],
        )
        .unwrap();
}

fn insert_wake(board: &Board, target: &str, reason: &str, status: &str, created_at: &str) {
    board
        .conn()
        .execute(
            "INSERT INTO wakes (target, reason, channel_id, message_id, status, created_at)
             VALUES (?1, ?2, NULL, NULL, ?3, ?4)",
            params![target, reason, status, created_at],
        )
        .unwrap();
}

fn hc_count(board: &Board) -> i64 {
    board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE target = 'director' AND reason = 'health_check'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

fn finish_director_wakes(board: &Board) {
    board
        .conn()
        .execute(
            "UPDATE wakes SET status = 'done' WHERE target = 'director'",
            [],
        )
        .unwrap();
}

fn active_build(board: &mut Board, slug: &str, ticket: Option<&str>) -> Build {
    board
        .create_build(
            slug,
            ticket,
            "main",
            &format!("ab/{slug}"),
            &format!("/tmp/{slug}"),
            None,
            10,
        )
        .unwrap()
}

fn ready_ticket(board: &mut Board, title: &str) -> Ticket {
    board.create_ticket(title, "", "ready", "main").unwrap()
}

fn set_ticket(board: &Board, id: &str, column: &str, value: &str) {
    board
        .conn()
        .execute(
            &format!("UPDATE tickets SET {column} = ?2 WHERE id = ?1"),
            params![id, value],
        )
        .unwrap();
}

fn hc(board: &mut Board, now: DateTime<Utc>, interval: u64) -> Option<Wake> {
    board
        .enqueue_director_health_check_if_due(now, interval, LOCAL)
        .unwrap()
}

fn queue_ids(board: &Board, scope: TicketSourceScope) -> Vec<String> {
    board
        .list_promotable_ready_tickets(scope)
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect()
}

#[test]
fn hc_fires_after_interval_from_general_fallback_on_fresh_board() {
    let (_d, mut board, _) = temp_board();
    active_build(&mut board, "alpha", None);
    let created = general_created(&board);

    assert!(hc(&mut board, created + secs(59), 60).is_none());
    assert_eq!(hc_count(&board), 0);
    let wake = hc(&mut board, created + secs(60), 60).expect("due one interval after init");
    assert_eq!(wake.target, "director");
    assert_eq!(wake.reason, HEALTH_CHECK_REASON);
    assert_eq!(wake.status, "pending");
    assert_eq!((wake.channel_id, wake.message_id), (None, None));
    assert_eq!(ts(&wake.created_at), created + secs(60));
    assert_eq!(hc_count(&board), 1);
}

#[test]
fn hc_older_board_anchors_on_latest_launch_not_general() {
    let (_d, mut board, _) = temp_board();
    active_build(&mut board, "alpha", None);
    set_general_created(&board, "2026-01-01T00:00:00Z");
    let now = ts("2026-12-05T12:00:00Z");
    insert_director_turn(
        &board,
        "t1",
        "2026-12-05T11:50:00+00:00",
        Some("2026-12-05T11:51:00+00:00"),
    );
    assert!(
        hc(&mut board, now, 1800).is_none(),
        "recent launch is the anchor"
    );

    let (_d2, mut old, _) = temp_board();
    active_build(&mut old, "alpha", None);
    set_general_created(&old, "2026-01-01T00:00:00Z");
    insert_director_turn(
        &old,
        "t1",
        "2026-12-05T11:00:00+00:00",
        Some("2026-12-05T11:01:00+00:00"),
    );
    assert!(hc(&mut old, now, 1800).is_some());
}

#[test]
fn hc_not_within_interval_of_director_launch() {
    let (_d, mut board, _) = temp_board();
    active_build(&mut board, "alpha", None);
    set_general_created(&board, "2026-01-01T00:00:00Z");
    // A failed director turn (non-zero exit, ended) still moves the anchor.
    insert_director_turn(
        &board,
        "failed",
        "2026-12-05T10:00:00Z",
        Some("2026-12-05T10:00:05Z"),
    );
    assert!(hc(&mut board, ts("2026-12-05T10:29:59Z"), 1800).is_none());
    assert!(hc(&mut board, ts("2026-12-05T10:30:00Z"), 1800).is_some());
}

#[test]
fn hc_not_within_interval_of_prior_health_check_wake() {
    let (_d, mut board, _) = temp_board();
    active_build(&mut board, "alpha", None);
    set_general_created(&board, "2026-01-01T00:00:00Z");
    // A `done` health-check wake still anchors the next one.
    insert_wake(
        &board,
        "director",
        "health_check",
        "done",
        "2026-12-05T10:00:00Z",
    );
    assert!(hc(&mut board, ts("2026-12-05T10:10:00Z"), 1800).is_none());
    assert_eq!(hc_count(&board), 1);
    assert!(hc(&mut board, ts("2026-12-05T10:30:00Z"), 1800).is_some());
    assert_eq!(hc_count(&board), 2);
}

#[test]
fn hc_anchor_compares_instants_not_text() {
    let (_d, mut board, _) = temp_board();
    active_build(&mut board, "alpha", None);
    set_general_created(&board, "2026-01-01T00:00:00Z");
    // Launch at 16:00Z written with a -05:00 offset; a health wake at 12:00Z sorts later as text.
    insert_director_turn(
        &board,
        "t1",
        "2026-12-05T11:00:00-05:00",
        Some("2026-12-05T11:00:01-05:00"),
    );
    insert_wake(
        &board,
        "director",
        "health_check",
        "done",
        "2026-12-05T12:00:00Z",
    );
    assert!(hc(&mut board, ts("2026-12-05T16:59:59Z"), 3600).is_none());
    assert!(hc(&mut board, ts("2026-12-05T17:00:00Z"), 3600).is_some());
}

#[test]
fn hc_anchor_keeps_same_millisecond_fractions_distinct() {
    let (_d, mut board, _) = temp_board();
    active_build(&mut board, "alpha", None);
    set_general_created(&board, "2026-01-01T00:00:00Z");
    // Same millisecond, different sub-millisecond fraction, mixed `Z` / `+00:00`.
    insert_director_turn(
        &board,
        "t1",
        "2026-12-05T10:00:00.000100Z",
        Some("2026-12-05T10:00:00.5Z"),
    );
    insert_wake(
        &board,
        "director",
        "health_check",
        "done",
        "2026-12-05T10:00:00.000900+00:00",
    );
    // 0.9996s after the later instant: not due (it would be due from the earlier one).
    assert!(hc(&mut board, ts("2026-12-05T10:00:01.000500Z"), 1).is_none());
    assert!(hc(&mut board, ts("2026-12-05T10:00:01.000900Z"), 1).is_some());

    // Same check with the later fraction on the launch side.
    let (_d2, mut other, _) = temp_board();
    active_build(&mut other, "alpha", None);
    set_general_created(&other, "2026-01-01T00:00:00Z");
    insert_director_turn(
        &other,
        "t1",
        "2026-12-05T10:00:00.000900+00:00",
        Some("2026-12-05T10:00:00.5Z"),
    );
    insert_director_turn(
        &other,
        "t0",
        "2026-12-05T10:00:00.000100Z",
        Some("2026-12-05T10:00:00.4Z"),
    );
    assert!(hc(&mut other, ts("2026-12-05T10:00:01.000500Z"), 1).is_none());
    assert!(hc(&mut other, ts("2026-12-05T10:00:01.000900Z"), 1).is_some());
}

#[test]
fn hc_future_anchor_is_not_due() {
    let (_d, mut board, _) = temp_board();
    active_build(&mut board, "alpha", None);
    insert_director_turn(
        &board,
        "t1",
        "2027-01-01T00:00:00Z",
        Some("2027-01-01T00:00:01Z"),
    );
    assert!(hc(&mut board, ts("2026-12-05T10:00:00Z"), 1).is_none());
}

#[test]
fn hc_not_when_director_wake_pending_or_running() {
    for status in ["pending", "running"] {
        let (_d, mut board, _) = temp_board();
        active_build(&mut board, "alpha", None);
        set_general_created(&board, "2026-01-01T00:00:00Z");
        insert_wake(
            &board,
            "director",
            "message",
            status,
            "2026-01-01T00:00:00Z",
        );
        assert!(
            hc(&mut board, ts("2026-12-05T10:00:00Z"), 60).is_none(),
            "director wake {status}"
        );
        assert_eq!(hc_count(&board), 0);
        finish_director_wakes(&board);
        assert!(hc(&mut board, ts("2026-12-05T10:00:00Z"), 60).is_some());
    }
    // A pending wake for some other target does not block it.
    let (_d, mut board, _) = temp_board();
    active_build(&mut board, "alpha", None);
    set_general_created(&board, "2026-01-01T00:00:00Z");
    insert_wake(
        &board,
        "lead:alpha",
        "message",
        "pending",
        "2026-01-01T00:00:00Z",
    );
    assert!(hc(&mut board, ts("2026-12-05T10:00:00Z"), 60).is_some());
}

#[test]
fn hc_not_when_director_turn_running() {
    let (_d, mut board, _) = temp_board();
    active_build(&mut board, "alpha", None);
    set_general_created(&board, "2026-01-01T00:00:00Z");
    insert_director_turn(&board, "running", "2026-01-01T00:00:00Z", None);
    assert!(hc(&mut board, ts("2026-12-05T10:00:00Z"), 60).is_none());
    board
        .conn()
        .execute(
            "UPDATE turn_runs SET ended_at = '2026-01-01T00:10:00Z' WHERE id = 'running'",
            [],
        )
        .unwrap();
    assert!(hc(&mut board, ts("2026-12-05T10:00:00Z"), 60).is_some());
}

#[test]
fn hc_no_work_none() {
    let (_d, mut board, _) = temp_board();
    set_general_created(&board, "2026-01-01T00:00:00Z");
    // Tickets that are not ready are not work.
    board.create_ticket("triage", "", "triage", "main").unwrap();
    board.create_ticket("icebox", "", "icebox", "main").unwrap();
    assert!(hc(&mut board, ts("2026-12-05T10:00:00Z"), 60).is_none());
    assert_eq!(hc_count(&board), 0);
}

#[test]
fn hc_work_from_each_non_terminal_status() {
    let now = ts("2026-12-05T10:00:00Z");
    for status in ["active", "waiting", "blocked", "ready_to_merge"] {
        let (_d, mut board, _) = temp_board();
        set_general_created(&board, "2026-01-01T00:00:00Z");
        active_build(&mut board, "alpha", None);
        board
            .conn()
            .execute("UPDATE builds SET status = ?1", params![status])
            .unwrap();
        assert!(hc(&mut board, now, 60).is_some(), "{status} build is work");
    }
    for status in ["merged", "aborted"] {
        let (_d, mut board, _) = temp_board();
        set_general_created(&board, "2026-01-01T00:00:00Z");
        active_build(&mut board, "alpha", None);
        board
            .conn()
            .execute("UPDATE builds SET status = ?1", params![status])
            .unwrap();
        assert!(
            hc(&mut board, now, 60).is_none(),
            "{status} build is not work"
        );
    }
}

#[test]
fn hc_ready_ticket_ignores_labels_and_assignee() {
    let (_d, mut board, _) = temp_board();
    set_general_created(&board, "2026-01-01T00:00:00Z");
    // No configured `ready_labels` / `ready_assignee` gate: the Board API takes no ticket
    // config beyond the source scope, so unlabelled / unassigned and otherwise-labelled
    // tickets both count.
    let plain = ready_ticket(&mut board, "plain");
    let labelled = board
        .create_ticket_with_options(
            "labelled",
            "",
            "ready",
            "main",
            &CreateTicketOptions {
                labels: vec!["not-the-ready-label".into()],
                assignees: vec!["someone-else".into()],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(queue_ids(&board, LOCAL), vec![plain.id, labelled.id]);
    assert!(hc(&mut board, ts("2026-12-05T10:00:00Z"), 60).is_some());
}

#[test]
fn hc_blocked_ready_ticket_not_work() {
    let (_d, mut board, _) = temp_board();
    set_general_created(&board, "2026-01-01T00:00:00Z");
    let blocker = board
        .create_ticket("blocker", "", "triage", "main")
        .unwrap();
    let blocked = board
        .create_ticket_with_options(
            "blocked",
            "",
            "ready",
            "main",
            &CreateTicketOptions {
                blocked_by: vec![blocker.id.clone()],
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!blocked.blockers_resolved);
    assert!(queue_ids(&board, LOCAL).is_empty());
    assert!(hc(&mut board, ts("2026-12-05T10:00:00Z"), 60).is_none());
}

#[test]
fn hc_ready_ticket_with_non_terminal_build_excluded() {
    let (_d, mut board, _) = temp_board();
    set_general_created(&board, "2026-01-01T00:00:00Z");
    let ticket = ready_ticket(&mut board, "in flight");
    // No `ticket:` lease row; only the non-terminal build excludes it.
    active_build(&mut board, "alpha", Some(&ticket.id));
    assert!(
        board
            .get_active_lease(&format!("ticket:{}", ticket.id))
            .unwrap()
            .is_none()
    );
    assert!(
        queue_ids(&board, LOCAL).is_empty(),
        "a ticket with a non-terminal build is not promotable"
    );
    // The build itself is still work.
    let now = ts("2026-12-05T10:00:00Z");
    assert!(hc(&mut board, now, 60).is_some(), "the build supplies work");
    finish_director_wakes(&board);

    // After abort the ticket (still `ready`) supplies the work instead.
    board.abort_build("alpha", "director", None).unwrap();
    assert!(board.list_builds(false).unwrap().is_empty());
    assert_eq!(
        board.get_ticket(&ticket.id).unwrap().unwrap().status,
        "ready"
    );
    assert_eq!(queue_ids(&board, LOCAL), vec![ticket.id.clone()]);
    assert!(
        hc(&mut board, now + secs(60), 60).is_some(),
        "the ticket supplies work"
    );
}

#[test]
fn hc_source_scope_respected() {
    let (_d, mut board, _) = temp_board();
    set_general_created(&board, "2026-01-01T00:00:00Z");
    let ext = ready_ticket(&mut board, "external");
    let mut mirrored = ext.clone();
    mirrored.source = "github".into();
    board
        .conn()
        .execute("DELETE FROM tickets WHERE id=?", [&ext.id])
        .unwrap();
    board.upsert_mirrored_ticket(&mirrored).unwrap();
    let now = ts("2026-12-05T10:00:00Z");
    assert!(queue_ids(&board, LOCAL).is_empty());
    assert!(hc(&mut board, now, 60).is_none());
    assert_eq!(
        queue_ids(&board, TicketSourceScope::External),
        vec![ext.id.clone()]
    );
    assert!(
        board
            .enqueue_director_health_check_if_due(now, 60, TicketSourceScope::External)
            .unwrap()
            .is_some()
    );

    let (_d2, mut local, _) = temp_board();
    set_general_created(&local, "2026-01-01T00:00:00Z");
    let t = ready_ticket(&mut local, "local");
    assert!(queue_ids(&local, TicketSourceScope::External).is_empty());
    assert!(
        local
            .enqueue_director_health_check_if_due(now, 60, TicketSourceScope::External)
            .unwrap()
            .is_none()
    );
    assert_eq!(queue_ids(&local, LOCAL), vec![t.id]);
}

#[test]
fn hc_work_disappears_before_enqueue() {
    let now = ts("2026-12-05T10:00:00Z");
    let (_d, mut board, _) = temp_board();
    set_general_created(&board, "2026-01-01T00:00:00Z");
    active_build(&mut board, "alpha", None);
    board.abort_build("alpha", "director", None).unwrap();
    assert!(hc(&mut board, now, 60).is_none());
    assert_eq!(hc_count(&board), 0);

    let (_d2, mut board, _) = temp_board();
    set_general_created(&board, "2026-01-01T00:00:00Z");
    let ready = ready_ticket(&mut board, "ready");
    let prereq = board.create_ticket("prereq", "", "triage", "main").unwrap();
    board.add_ticket_blocker(&ready.id, &prereq.id).unwrap();
    assert!(hc(&mut board, now, 60).is_none());
    assert_eq!(hc_count(&board), 0);
}

#[test]
fn hc_two_connections_race_exactly_one_wake() {
    let (_d, mut board, db) = temp_board();
    set_general_created(&board, "2026-01-01T00:00:00Z");
    active_build(&mut board, "alpha", None);
    let now = ts("2026-12-05T10:00:00Z");
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let db = db.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let mut b = Board::open(&db).unwrap();
                barrier.wait();
                b.enqueue_director_health_check_if_due(now, 60, LOCAL)
                    .unwrap()
                    .is_some()
            })
        })
        .collect();
    let fired: usize = handles
        .into_iter()
        .map(|h| usize::from(h.join().unwrap()))
        .sum();
    assert_eq!(fired, 1);
    assert_eq!(hc_count(&board), 1);
}

#[test]
fn hc_interval_zero_none() {
    let (_d, mut board, _) = temp_board();
    set_general_created(&board, "2026-01-01T00:00:00Z");
    active_build(&mut board, "alpha", None);
    assert!(hc(&mut board, ts("2026-12-05T10:00:00Z"), 0).is_none());
    assert_eq!(hc_count(&board), 0);
    // Out-of-range intervals from direct callers error instead of wrapping.
    assert!(
        board
            .enqueue_director_health_check_if_due(ts("2026-12-05T10:00:00Z"), u64::MAX, LOCAL)
            .is_err()
    );
}

#[test]
fn hc_unparseable_anchor_errors() {
    let (_d, mut board, _) = temp_board();
    set_general_created(&board, "2026-01-01T00:00:00Z");
    active_build(&mut board, "alpha", None);
    insert_director_turn(
        &board,
        "ok",
        "2026-01-01T00:00:00Z",
        Some("2026-01-01T00:00:01Z"),
    );
    insert_director_turn(&board, "bad", "garbage", Some("garbage"));
    let err = board
        .enqueue_director_health_check_if_due(ts("2026-12-05T10:00:00Z"), 60, LOCAL)
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("turn_runs.started_at"),
        "{err:#}"
    );
    assert_eq!(hc_count(&board), 0);

    // An unparseable `#general` fallback anchor also fails closed.
    let (_d2, mut fresh, _) = temp_board();
    active_build(&mut fresh, "alpha", None);
    set_general_created(&fresh, "not a time");
    let err = fresh
        .enqueue_director_health_check_if_due(ts("2026-12-05T10:00:00Z"), 60, LOCAL)
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("channels.created_at"),
        "{err:#}"
    );
    assert_eq!(hc_count(&fresh), 0);
}

#[test]
fn hc_missing_general_without_history_fails_closed() {
    let (_d, mut board, _) = temp_board();
    active_build(&mut board, "alpha", None);
    board
        .conn()
        .execute("DELETE FROM channels WHERE id = 'general'", [])
        .unwrap();
    assert!(hc(&mut board, ts("2099-01-01T00:00:00Z"), 60).is_none());
}

#[test]
fn promotable_ready_tickets_order() {
    let (_d, mut board, _) = temp_board();
    let low = ready_ticket(&mut board, "low");
    let normal_new = ready_ticket(&mut board, "normal new");
    let normal_old = ready_ticket(&mut board, "normal old");
    let urgent = ready_ticket(&mut board, "urgent");
    let high = ready_ticket(&mut board, "high");
    let tie_b = ready_ticket(&mut board, "tie b");
    let tie_a = ready_ticket(&mut board, "tie a");
    set_ticket(&board, &low.id, "priority", "low");
    set_ticket(&board, &urgent.id, "priority", "urgent");
    set_ticket(&board, &high.id, "priority", "high");
    set_ticket(&board, &normal_new.id, "created_at", "2026-12-02T00:00:00Z");
    // Older instant, written with an offset that sorts later as text.
    set_ticket(
        &board,
        &normal_old.id,
        "created_at",
        "2026-12-01T23:00:00-05:00",
    );
    set_ticket(&board, &tie_a.id, "created_at", "2026-12-03T00:00:00Z");
    set_ticket(&board, &tie_b.id, "created_at", "2026-12-03T00:00:00+00:00");

    let mut expected_ties = [tie_a.id.clone(), tie_b.id.clone()];
    expected_ties.sort();
    assert_eq!(
        queue_ids(&board, LOCAL),
        vec![
            urgent.id,
            high.id,
            normal_new.id,
            normal_old.id,
            expected_ties[0].clone(),
            expected_ties[1].clone(),
            low.id,
        ]
    );

    // Unknown priorities sort last; unparseable `created_at` sorts after parseable ones.
    let mut unknown = board.get_ticket(&tie_a.id).unwrap().unwrap();
    unknown.priority = "someday".into();
    let mut lowest = unknown.clone();
    lowest.priority = "low".into();
    assert_eq!(promotion_order(&lowest, &unknown), Ordering::Less);
    let mut garbage = lowest.clone();
    garbage.created_at = "garbage".into();
    garbage.id = "A-0".into();
    assert_eq!(promotion_order(&lowest, &garbage), Ordering::Less);
}

#[test]
fn build_health_signals_reflect_board_rows() {
    let (_d, mut board, _) = temp_board();
    let build = active_build(&mut board, "alpha", None);
    let s = board.build_health_signals(&build).unwrap();
    assert!(!s.running_turn && !s.pending_wake && !s.armed_timer && !s.queued_job);

    board
        .post_message("alpha", None, "coder:alpha", "hello", &[])
        .unwrap();
    let last = board
        .post_message("alpha", None, "user", "latest", &[])
        .unwrap();
    board
        .enqueue_specialist_job(&build.id, "planner", None, "plan", false, false)
        .unwrap();
    board
        .set_timer("lead:alpha", "alpha", "check back", 600)
        .unwrap();
    board
        .conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, build_id, runner, started_at)
             VALUES ('tr', 'lead:alpha', ?1, 'claude', '2026-12-05T10:00:00Z')",
            params![build.id],
        )
        .unwrap();
    let s = board.build_health_signals(&build).unwrap();
    assert_eq!(s.last_post, Some((last.created_at, "user".to_string())));
    assert!(s.running_turn && s.armed_timer && s.queued_job);
    // Posts by `user` in `#alpha` wake the Lead.
    assert!(s.pending_wake);
}

#[test]
fn external_agent_wakes_are_not_health_signals() {
    // ADR 019 §1: pending `external:*` wakes never make the Director busy.
    let (_d, mut board, _) = temp_board();
    let build = active_build(&mut board, "alpha", None);
    set_general_created(&board, "2026-01-01T00:00:00Z");
    for target in ["external:claude", "external", "external:alpha"] {
        insert_wake(&board, target, "mention", "pending", "2026-01-01T00:00:00Z");
    }
    // A real mention in the build channel also enqueues one.
    board
        .post_message("alpha", None, "lead:alpha", "@external:claude hi", &[])
        .unwrap();
    assert!(hc(&mut board, ts("2026-12-05T10:00:00Z"), 60).is_some());

    // Not a build's pending Lead wake either, even when the external name equals the slug.
    let s = board.build_health_signals(&build).unwrap();
    assert!(!s.pending_wake);
}
