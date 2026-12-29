//! `ab timer list` / checked cancel: kinds, filters, ordering, and the fallback-hold guard.

use rusqlite::params;
use tempfile::TempDir;

use super::failover::DIRECTOR_COOLDOWN_TIMER_NOTE;
use super::overrides::ClearOverrides;
use super::*;
use crate::runner_overrides::DIRECTOR_FALLBACK_HOLD_LEASE;

fn board() -> (TempDir, Board) {
    let dir = TempDir::new().unwrap();
    let board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
    (dir, board)
}

fn insert_timer(board: &Board, id: &str, target: &str, note: &str, fire_at: &str, status: &str) {
    board
        .conn()
        .execute(
            "INSERT INTO timers (id, target, channel_id, note, fire_at, status, created_at)
             VALUES (?1, ?2, 'general', ?3, ?4, ?5, '2026-01-01T00:00:00+00:00')",
            params![id, target, note, fire_at, status],
        )
        .unwrap();
}

fn put_hold(board: &Board, holder: &str, expires_at: &str) {
    board
        .conn()
        .execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at)
             VALUES (?1, ?2, ?3, '2026-01-01T00:00:00+00:00')
             ON CONFLICT(resource) DO UPDATE SET holder = excluded.holder,
               expires_at = excluded.expires_at",
            params![DIRECTOR_FALLBACK_HOLD_LEASE, holder, expires_at],
        )
        .unwrap();
}

/// GaveUp-shaped hold: cooldown timer plus an active `timer:<id>` lease.
fn install_hold(board: &mut Board) -> Timer {
    let timer = board
        .set_timer("director", "general", DIRECTOR_COOLDOWN_TIMER_NOTE, 3600)
        .unwrap();
    put_hold(board, &format!("timer:{}", timer.id), &timer.fire_at);
    timer
}

fn status_of(board: &Board, id: &str) -> String {
    board
        .conn()
        .query_row(
            "SELECT status FROM timers WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .unwrap()
}

fn ids(entries: &[TimerEntry]) -> Vec<&str> {
    entries.iter().map(|e| e.timer.id.as_str()).collect()
}

#[test]
fn list_timer_entries_filters_by_status_and_target_and_orders_by_fire_at() {
    let (_d, board) = board();
    insert_timer(
        &board,
        "t3",
        "director",
        "c",
        "2099-01-03T00:00:00+00:00",
        "pending",
    );
    insert_timer(
        &board,
        "t1",
        "director",
        "a",
        "2099-01-01T00:00:00+00:00",
        "pending",
    );
    insert_timer(
        &board,
        "t2",
        "lead:x",
        "b",
        "2099-01-02T00:00:00+00:00",
        "pending",
    );
    insert_timer(
        &board,
        "t0",
        "director",
        "z",
        "2099-01-01T00:00:00+00:00",
        "fired",
    );
    insert_timer(
        &board,
        "t4",
        "lead:x",
        "d",
        "2099-01-04T00:00:00+00:00",
        "cancelled",
    );

    let all = board.list_timer_entries(None, None).unwrap();
    assert_eq!(ids(&all), ["t0", "t1", "t2", "t3", "t4"]);
    let pending = board.list_timer_entries(Some("pending"), None).unwrap();
    assert_eq!(ids(&pending), ["t1", "t2", "t3"]);
    let dir = board
        .list_timer_entries(Some("pending"), Some("director"))
        .unwrap();
    assert_eq!(ids(&dir), ["t1", "t3"]);
    let lead_all = board.list_timer_entries(None, Some("lead:x")).unwrap();
    assert_eq!(ids(&lead_all), ["t2", "t4"]);
    let fired = board.list_timer_entries(Some("fired"), None).unwrap();
    assert_eq!(ids(&fired), ["t0"]);
    assert!(
        board
            .list_timer_entries(Some("pending"), Some("lead:none"))
            .unwrap()
            .is_empty()
    );
    assert!(all.iter().all(|e| e.kind == TimerKind::Scheduled));
}

#[test]
fn timer_entry_serializes_flat_with_kind() {
    let (_d, board) = board();
    insert_timer(
        &board,
        "t1",
        "director",
        "n",
        "2099-01-01T00:00:00+00:00",
        "pending",
    );
    let entries = board.list_timer_entries(None, None).unwrap();
    let v = serde_json::to_value(&entries).unwrap();
    let obj = v[0].as_object().unwrap();
    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "channel_id",
            "created_at",
            "fire_at",
            "id",
            "kind",
            "note",
            "status",
            "target"
        ]
    );
    assert_eq!(obj["kind"], "scheduled");
}

#[test]
fn classification_marks_active_hold_and_cooldown_note_as_fallback_hold() {
    let (_d, mut board) = board();
    let hold = install_hold(&mut board);
    let ordinary = board
        .set_timer("director", "escalations", "proceed unless vetoed", 600)
        .unwrap();
    board
        .create_build("x", None, "main", "ab/x", "/tmp/x", None, 10)
        .unwrap();
    // A lead timer reusing the cooldown note is not the Director's hold.
    let lead = board
        .set_timer("lead:x", "general", DIRECTOR_COOLDOWN_TIMER_NOTE, 600)
        .unwrap();
    let entries = board.list_timer_entries(Some("pending"), None).unwrap();
    let kind = |id: &str| entries.iter().find(|e| e.timer.id == id).unwrap().kind;
    assert_eq!(kind(&hold.id), TimerKind::FallbackHold);
    assert_eq!(kind(&ordinary.id), TimerKind::Scheduled);
    assert_eq!(kind(&lead.id), TimerKind::Scheduled);
    assert_eq!(
        serde_json::to_value(entries.iter().find(|e| e.timer.id == hold.id).unwrap()).unwrap()["kind"],
        "fallback_hold"
    );

    // Lease expired: the note still marks the cooldown timer.
    put_hold(
        &board,
        &format!("timer:{}", hold.id),
        "2000-01-01T00:00:00+00:00",
    );
    let entries = board.list_timer_entries(None, Some("director")).unwrap();
    let kind = |id: &str| entries.iter().find(|e| e.timer.id == id).unwrap().kind;
    assert_eq!(kind(&hold.id), TimerKind::FallbackHold);
    assert_eq!(kind(&ordinary.id), TimerKind::Scheduled);

    // An active lease naming an arbitrary timer marks it, whatever its note.
    put_hold(
        &board,
        &format!("timer:{}", ordinary.id),
        "2099-01-01T00:00:00+00:00",
    );
    let entries = board.list_timer_entries(None, Some("director")).unwrap();
    let kind = |id: &str| entries.iter().find(|e| e.timer.id == id).unwrap().kind;
    assert_eq!(kind(&ordinary.id), TimerKind::FallbackHold);
}

#[test]
fn timer_kind_is_pure_over_hold_id_and_note() {
    let t = |target: &str, note: &str| Timer {
        id: "tmr_1".into(),
        target: target.into(),
        channel_id: "general".into(),
        note: note.into(),
        fire_at: "2099-01-01T00:00:00+00:00".into(),
        status: "pending".into(),
        created_at: "2026-01-01T00:00:00+00:00".into(),
    };
    assert_eq!(timer_kind(&t("director", "x"), None), TimerKind::Scheduled);
    assert_eq!(
        timer_kind(&t("director", "x"), Some("tmr_2")),
        TimerKind::Scheduled
    );
    assert_eq!(
        timer_kind(&t("director", "x"), Some("tmr_1")),
        TimerKind::FallbackHold
    );
    assert_eq!(
        timer_kind(&t("director", DIRECTOR_COOLDOWN_TIMER_NOTE), None),
        TimerKind::FallbackHold
    );
    assert_eq!(
        timer_kind(&t("lead:a", DIRECTOR_COOLDOWN_TIMER_NOTE), None),
        TimerKind::Scheduled
    );
}

#[test]
fn cancel_timer_checked_cancels_pending_and_noops_otherwise() {
    let (_d, mut board) = board();
    let t = board
        .set_timer("director", "general", "check", 600)
        .unwrap();
    assert_eq!(
        board.cancel_timer_checked(&t.id).unwrap(),
        TimerCancel::Cancelled
    );
    assert_eq!(status_of(&board, &t.id), "cancelled");
    assert_eq!(
        board.cancel_timer_checked(&t.id).unwrap(),
        TimerCancel::NotPending
    );
    assert_eq!(status_of(&board, &t.id), "cancelled");

    insert_timer(
        &board,
        "fired1",
        "director",
        "n",
        "2000-01-01T00:00:00+00:00",
        "fired",
    );
    assert_eq!(
        board.cancel_timer_checked("fired1").unwrap(),
        TimerCancel::NotPending
    );
    assert_eq!(status_of(&board, "fired1"), "fired");
    assert_eq!(
        board.cancel_timer_checked("nope").unwrap(),
        TimerCancel::NotPending
    );
}

#[test]
fn cancel_timer_checked_refuses_active_hold_timer_and_keeps_hold() {
    let (_d, mut board) = board();
    let hold = install_hold(&mut board);
    let before = board.director_fallback_hold().unwrap().unwrap();
    assert_eq!(
        board.cancel_timer_checked(&hold.id).unwrap(),
        TimerCancel::FallbackHold
    );
    assert_eq!(status_of(&board, &hold.id), "pending");
    let after = board.director_fallback_hold().unwrap().unwrap();
    assert_eq!(after.holder, format!("timer:{}", hold.id));
    assert_eq!(after.holder, before.holder);
    assert_eq!(after.expires_at, before.expires_at);

    // Other timers still cancel while the hold is active.
    let other = board.set_timer("director", "general", "ping", 600).unwrap();
    assert_eq!(
        board.cancel_timer_checked(&other.id).unwrap(),
        TimerCancel::Cancelled
    );

    // The lift path is unaffected: it still cancels the hold timer.
    let out = board
        .clear_runner_overrides(&ClearOverrides::Scopes(vec!["director".into()]), "user")
        .unwrap();
    assert!(out.hold_lifted);
    assert_eq!(status_of(&board, &hold.id), "cancelled");
    assert!(board.director_fallback_hold().unwrap().is_none());
}

#[test]
fn cancel_timer_checked_cancels_hold_timer_once_lease_expired() {
    let (_d, mut board) = board();
    let hold = install_hold(&mut board);
    put_hold(
        &board,
        &format!("timer:{}", hold.id),
        "2000-01-01T00:00:00+00:00",
    );
    assert_eq!(
        board.cancel_timer_checked(&hold.id).unwrap(),
        TimerCancel::Cancelled
    );
    assert_eq!(status_of(&board, &hold.id), "cancelled");
}

#[test]
fn active_non_timer_holder_is_preserved_and_still_lifted() {
    let (_d, mut board) = board();
    put_hold(&board, "manual", "2099-01-01T00:00:00+00:00");
    assert_eq!(
        Board::active_fallback_hold_holder(board.conn(), &now_rfc3339()).unwrap(),
        Some("manual".to_string())
    );
    let t = board.set_timer("director", "general", "ping", 600).unwrap();
    assert_eq!(
        board.cancel_timer_checked(&t.id).unwrap(),
        TimerCancel::Cancelled
    );
    // Lift still deletes an active non-timer hold (and cancels no timer).
    let out = board
        .clear_runner_overrides(&ClearOverrides::Scopes(vec!["director".into()]), "user")
        .unwrap();
    assert!(out.hold_lifted);
    assert!(board.director_fallback_hold().unwrap().is_none());
}

#[test]
fn format_timer_list_line_collapses_note_and_marks_hold() {
    let timer = Timer {
        id: "tmr_1".into(),
        target: "director".into(),
        channel_id: "escalations".into(),
        note: "line one\n  line two".into(),
        fire_at: "2099-01-01T00:00:00+00:00".into(),
        status: "pending".into(),
        created_at: "2026-01-01T00:00:00+00:00".into(),
    };
    let mut entry = TimerEntry {
        timer,
        kind: TimerKind::Scheduled,
    };
    assert_eq!(
        format_timer_list_line(&entry),
        "tmr_1  pending  director  #escalations  fires 2099-01-01T00:00:00+00:00  line one line two"
    );
    entry.kind = TimerKind::FallbackHold;
    assert!(
        format_timer_list_line(&entry)
            .ends_with("  [fallback-hold cooldown — lift with `ab runner clear director`]")
    );
}
