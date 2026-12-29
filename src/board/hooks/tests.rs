use std::path::Path;

use chrono::{Duration as ChronoDuration, Utc};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::board::Board;
use crate::board::health::TicketSourceScope;

const PRE_HOOKS_FIXTURE: &str = include_str!("../../../tests/fixtures/board_schema_pre_hooks.sql");

fn temp_board() -> (TempDir, Board) {
    let dir = TempDir::new().unwrap();
    let board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
    (dir, board)
}

fn events(b: &Board) -> Vec<BoardEvent> {
    b.list_events_after(0, 10_000).unwrap()
}

fn hold_lease(b: &Board, holder: &str) {
    b.conn()
        .execute(
            "INSERT OR REPLACE INTO leases (resource, holder, expires_at, acquired_at)
             VALUES ('supervisor', ?1, '9999-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
            params![holder],
        )
        .unwrap();
}

fn count(b: &Board, sql: &str) -> i64 {
    b.conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

fn object_exists(conn: &Connection, kind: &str, name: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = ?1 AND name = ?2)",
        params![kind, name],
        |r| r.get(0),
    )
    .unwrap()
}

fn assert_event_log_objects(conn: &Connection) {
    for t in ["board_events", "hook_cursors"] {
        assert!(object_exists(conn, "table", t), "{t}");
    }
    assert!(object_exists(conn, "index", EVENT_CREATED_INDEX));
    for t in EVENT_TRIGGER_NAMES {
        assert!(object_exists(conn, "trigger", t), "{t}");
    }
}

#[test]
fn fresh_board_has_the_journal_and_is_current() {
    let (_d, board) = temp_board();
    assert_event_log_objects(board.conn());
    assert!(Board::schema_is_current(board.conn()).unwrap());
    assert_eq!(board.latest_event_id().unwrap(), 0);
}

#[test]
fn open_default_keeps_busy_timeout_and_wal() {
    let (_d, board) = temp_board();
    let timeout: i64 = board
        .conn()
        .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
        .unwrap();
    assert_eq!(timeout, 5000);
    let mode: String = board
        .conn()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode.to_lowercase(), "wal");
}

/// Snapshot history: every envelope field comes from the event-time payload, unaffected by
/// later edits or deletes.
#[test]
fn build_history_is_snapshotted_at_event_time() {
    let (_d, mut board) = temp_board();
    let ticket = board
        .create_ticket("Original title", "", "ready", "main")
        .unwrap();
    // 1. A cursor exists before the build does (start from now).
    let cursor = board
        .ensure_hook_cursor_guarded("h", None)
        .unwrap()
        .unwrap();
    assert_eq!(cursor.last_event_id, 0);
    let build = board
        .create_build("snap", Some(&ticket.id), "main", "ab/snap", "/wt", None, 75)
        .unwrap();
    // 2. Stage change; blocked with a reason; summary-only (no row); same-value status (no row).
    board
        .update_build_fields("snap", None, Some("coding"), Some("Coding"), None, None)
        .unwrap();
    board
        .update_build_fields(
            "snap",
            Some("blocked"),
            None,
            Some("Waiting on X"),
            Some(Some("needs X")),
            None,
        )
        .unwrap();
    board
        .update_build_fields("snap", None, None, Some("only the summary"), None, None)
        .unwrap();
    board
        .conn()
        .execute(
            "UPDATE builds SET status = 'blocked' WHERE slug = 'snap'",
            [],
        )
        .unwrap();
    // 3. A combined stage + status update.
    board
        .update_build_fields(
            "snap",
            Some("merged"),
            Some("done"),
            Some("Landed"),
            Some(None),
            None,
        )
        .unwrap();
    // 4. Later mutations of every referent.
    board
        .conn()
        .execute(
            "UPDATE tickets SET title = 'Retitled' WHERE id = ?1",
            params![ticket.id],
        )
        .unwrap();
    board
        .conn()
        .execute(
            "UPDATE builds SET summary = 'rewritten' WHERE slug = 'snap'",
            [],
        )
        .unwrap();
    board
        .conn()
        .execute("DELETE FROM messages WHERE channel_id = 'snap'", [])
        .unwrap();

    // 5. The journal, read afterwards.
    let rows: Vec<(String, Value)> = events(&board)
        .into_iter()
        .map(|e| {
            assert_eq!(e.build_id.as_deref(), Some(build.id.as_str()));
            (e.source, e.payload)
        })
        .collect();
    let sources: Vec<&str> = rows.iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(
        sources,
        [
            "build_insert",
            "build_stage",
            "build_status",
            "build_stage",
            "build_status"
        ]
    );
    let build_ref = json!({
        "id": build.id, "slug": "snap", "ticket_id": ticket.id,
        "branch": "ab/snap", "target_branch": "main",
        "completion_mode":"automatic","change_count":1,
    });
    let ticket_ref = json!({ "id": ticket.id, "title": "Original title","canonical_id":ticket.id,"source_id":"local:board" });
    for (_, p) in &rows {
        assert_eq!(p["build"], build_ref);
        assert_eq!(
            p["ticket"], ticket_ref,
            "ticket title is the event-time one"
        );
    }
    assert_eq!(
        rows[0].1,
        json!({"build": build_ref, "ticket": ticket_ref, "status": "active", "stage": "init",
               "summary": "Build created", "blocked_reason": null})
    );
    assert_eq!(
        rows[1].1,
        json!({"build": build_ref, "ticket": ticket_ref, "from": "init", "to": "coding",
               "status": "active", "prev_status": "active", "summary": "Coding"})
    );
    assert_eq!(
        rows[2].1,
        json!({"build": build_ref, "ticket": ticket_ref, "from": "active", "to": "blocked",
               "stage": "coding", "prev_stage": "coding", "summary": "Waiting on X",
               "blocked_reason": "needs X"})
    );
    // 6. The combined transition: stage row then status row, both with NEW stage and status.
    assert_eq!(
        rows[3].1,
        json!({"build": build_ref, "ticket": ticket_ref, "from": "coding", "to": "done",
               "status": "merged", "prev_status": "blocked", "summary": "Landed"})
    );
    assert_eq!(
        rows[4].1,
        json!({"build": build_ref, "ticket": ticket_ref, "from": "blocked", "to": "merged",
               "stage": "done", "prev_stage": "coding", "summary": "Landed",
               "blocked_reason": null})
    );
    // Ids are delivery order.
    let ids: Vec<i64> = events(&board).iter().map(|e| e.id).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn messages_snapshot_build_refs_only_in_build_channels() {
    let (_d, mut board) = temp_board();
    let ticket = board.create_ticket("T title", "", "ready", "main").unwrap();
    let build = board
        .create_build("m", Some(&ticket.id), "main", "ab/m", "/wt", None, 75)
        .unwrap();
    let before = board.latest_event_id().unwrap();
    let msg = board
        .post_message("m", None, "lead:m", "hello @director", &[])
        .unwrap();
    board
        .post_message("general", None, "user", "hi", &[])
        .unwrap();
    let rows = board.list_events_after(before, 10).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].source, "message");
    assert_eq!(rows[0].build_id.as_deref(), Some(build.id.as_str()));
    let p = &rows[0].payload;
    assert_eq!(p["message_id"], json!(msg.id));
    assert_eq!(p["channel"], "m");
    assert_eq!(p["author"], "lead:m");
    assert_eq!(p["body"], "hello @director");
    assert_eq!(p["body_truncated"], json!(false));
    assert_eq!(p["mentions"], json!(["director"]));
    assert_eq!(p["thread_id"], Value::Null);
    assert_eq!(p["build"]["slug"], "m");
    assert_eq!(p["ticket"]["title"], "T title");
    assert_eq!(rows[1].build_id, None);
    assert_eq!(rows[1].payload["build"], Value::Null);
    assert_eq!(rows[1].payload["ticket"], Value::Null);
    // Snapshot survives deleting the message.
    board
        .conn()
        .execute("DELETE FROM messages WHERE id = ?1", params![msg.id])
        .unwrap();
    assert_eq!(
        board.list_events_after(before, 10).unwrap()[0].payload["body"],
        "hello @director"
    );
}

#[test]
fn long_message_bodies_are_capped_and_flagged() {
    let (_d, mut board) = temp_board();
    let body = "é".repeat(MESSAGE_BODY_CAP + 10);
    board
        .post_message("general", None, "user", &body, &[])
        .unwrap();
    board
        .post_message("general", None, "user", &"x".repeat(MESSAGE_BODY_CAP), &[])
        .unwrap();
    let rows = events(&board);
    let b0 = rows[0].payload["body"].as_str().unwrap();
    assert_eq!(b0.chars().count(), MESSAGE_BODY_CAP);
    assert_eq!(rows[0].payload["body_truncated"], json!(true));
    assert_eq!(rows[1].payload["body_truncated"], json!(false));
}

#[test]
fn briefing_changes_on_general_only() {
    let (_d, mut board) = temp_board();
    let build = board
        .create_build("b", None, "main", "ab/b", "/wt", None, 75)
        .unwrap();
    let before = board.latest_event_id().unwrap();
    board
        .set_pinned_summary("general", "NEEDS YOUR INPUT\n1. x")
        .unwrap();
    board.set_pinned_summary("general", "FYI all good").unwrap();
    board.set_pinned_summary("general", "FYI all good").unwrap(); // unchanged: no row
    board.clear_pinned_summary("general").unwrap();
    board.set_pinned_summary("general", "  ").unwrap();
    board.set_pinned_summary("b", "pin").unwrap(); // not general: no row
    let rows = board.list_events_after(before, 10).unwrap();
    let got: Vec<(Value, Value)> = rows
        .iter()
        .map(|e| {
            assert_eq!(e.source, "briefing");
            assert_eq!(e.build_id, None);
            (e.payload["text"].clone(), e.payload["had_text"].clone())
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (json!("NEEDS YOUR INPUT\n1. x"), json!(false)),
            (json!("FYI all good"), json!(true)),
            (Value::Null, json!(true)),
            (json!("  "), json!(false)),
        ]
    );
    let _ = build;
}

#[test]
fn orphaned_builds_are_journaled_with_the_health_wake_only() {
    let (_d, mut board) = temp_board();
    let ticket = board.create_ticket("Orphan", "", "ready", "main").unwrap();
    let orphan = board
        .create_build("orph", Some(&ticket.id), "main", "ab/orph", "/wt", None, 75)
        .unwrap();
    board
        .create_build("busy", None, "main", "ab/busy", "/wt2", None, 75)
        .unwrap();
    board
        .post_message("orph", None, "lead:orph", "last words", &[])
        .unwrap();
    // `busy` has a pending Lead wake, so it is not orphaned.
    board
        .conn()
        .execute(
            "INSERT INTO wakes (target, reason, status, created_at) VALUES ('lead:busy', 'x', 'pending', ?1)",
            params![Utc::now().to_rfc3339()],
        )
        .unwrap();
    let orphaned = |b: &Board| -> Vec<BoardEvent> {
        events(b)
            .into_iter()
            .filter(|e| e.source == "build_orphaned")
            .collect()
    };
    let later = Utc::now() + ChronoDuration::hours(3);
    // Disabled interval: no wake, no event.
    assert!(
        board
            .enqueue_director_health_check_if_due(later, 0, TicketSourceScope::Local)
            .unwrap()
            .is_none()
    );
    assert!(orphaned(&board).is_empty());
    let wake = board
        .enqueue_director_health_check_if_due(later, 60, TicketSourceScope::Local)
        .unwrap();
    assert!(wake.is_some());
    let rows = orphaned(&board);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].build_id.as_deref(), Some(orphan.id.as_str()));
    let p = &rows[0].payload;
    assert_eq!(p["build"]["slug"], "orph");
    assert_eq!(
        p["ticket"],
        json!({"id": ticket.id, "title": "Orphan","source_id":"local:board","canonical_id":ticket.id})
    );
    assert_eq!(p["status"], "active");
    assert_eq!(p["stage"], "init");
    assert_eq!(p["last_post_author"], "lead:orph");
    assert!(p["last_post_at"].is_string());
    // A pending health wake blocks re-enqueue, so no new events either.
    assert!(
        board
            .enqueue_director_health_check_if_due(later, 60, TicketSourceScope::Local)
            .unwrap()
            .is_none()
    );
    assert_eq!(orphaned(&board).len(), 1);
}

#[test]
fn explicit_rows_record_in_the_callers_transaction() {
    let (_d, mut board) = temp_board();
    {
        let tx = board.write_tx().unwrap();
        Board::record_event_tx(
            &tx,
            ExplicitEventSource::DirectorFailover,
            None,
            &json!({"turn_id": "t"}),
        )
        .unwrap();
        // Dropped without commit: rolled back with the caller's write.
    }
    assert!(events(&board).is_empty());
    let tx = board.write_tx().unwrap();
    let id = Board::record_event_tx(
        &tx,
        ExplicitEventSource::DirectorGaveUp,
        Some("bld_x"),
        &json!({"turn_id": "t"}),
    )
    .unwrap();
    tx.commit().unwrap();
    let rows = events(&board);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, id);
    assert_eq!(rows[0].source, "director_gave_up");
    assert_eq!(rows[0].build_id.as_deref(), Some("bld_x"));
    assert!(rows[0].created_at.ends_with('Z'));
}

fn fixture_db(dir: &Path, sql: &str) -> std::path::PathBuf {
    let path = dir.join("board.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(sql).unwrap();
    path
}

fn table_rows(conn: &Connection, table: &str) -> Vec<String> {
    // `channels` gains the nullable `peer` (ADR 025) and `archived_at` (ADR 027) columns in
    // migration; compare the columns the fixture had (callers assert both are NULL separately).
    let table = if table == "builds"
        && Board::table_columns(conn, "changes")
            .unwrap()
            .contains("id")
    {
        "build_compat"
    } else {
        table
    };
    let cols = if table == "build_compat" {
        "id,slug,ticket_id,target_branch,branch,worktree_path,status,stage,summary,head_sha,verify_receipt_id,verify_sha,verify_status,blocked_reason,turns_used,turns_budget,merge_approved_by,merge_approved_sha,merge_approved_at,created_at,updated_at,pr_url,pr_number,pr_state,pr_head_sha,merge_approval_json"
    } else if table == "channels" {
        "id, kind, build_id, pinned_summary, created_at"
    } else {
        "*"
    };
    let order = if table == "build_compat" {
        "id"
    } else {
        "rowid"
    };
    let mut stmt = conn
        .prepare(&format!("SELECT {cols} FROM {table} ORDER BY {order}"))
        .unwrap();
    let n = stmt
        .column_names()
        .iter()
        .take_while(|n| !matches!(**n, "lead_instance_id" | "author_instance_id" | "source_id"))
        .count();
    stmt.query_map([], |r| {
        let mut cols = Vec::new();
        for i in 0..n {
            cols.push(format!("{:?}", r.get::<_, rusqlite::types::Value>(i)?));
        }
        Ok(cols.join("|"))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

#[test]
fn migrates_a_real_pre_hooks_board() {
    let dir = TempDir::new().unwrap();
    let path = fixture_db(dir.path(), PRE_HOOKS_FIXTURE);
    let before: Vec<Vec<String>> = {
        let conn = Connection::open(&path).unwrap();
        assert!(!Board::schema_is_current(&conn).unwrap());
        ["tickets", "builds", "channels", "messages"]
            .iter()
            .map(|t| table_rows(&conn, t))
            .collect()
    };
    let mut board = Board::open(&path).unwrap();
    board
        .migrate_as(false, &[crate::board::changes::fixture()])
        .unwrap();
    assert_event_log_objects(board.conn());
    assert!(Board::schema_is_current(board.conn()).unwrap());
    let after: Vec<Vec<String>> = ["tickets", "builds", "channels", "messages"]
        .iter()
        .map(|t| table_rows(board.conn(), t))
        .collect();
    assert_eq!(before, after, "existing data is untouched");
    assert!(
        !board
            .conn()
            .prepare("SELECT 1 FROM tickets WHERE canonical_id IS NOT id")
            .unwrap()
            .exists([])
            .unwrap()
    );
    let with_peer: i64 = board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM channels WHERE peer IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(with_peer, 0, "migrated channels carry no peer");
    let archived: i64 = board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM channels WHERE archived_at IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(archived, 0, "migrated channels are not archived");
    // Nothing is backfilled: the journal starts empty.
    assert!(events(&board).is_empty());
}

#[test]
fn tickets_rebuild_runs_with_event_triggers_present() {
    let dir = TempDir::new().unwrap();
    // An older tickets DDL without 'icebox' forces the tickets rebuild...
    let old = PRE_HOOKS_FIXTURE.replace("'triage', 'icebox', 'ready'", "'triage', 'ready'");
    assert_ne!(old, PRE_HOOKS_FIXTURE);
    let path = fixture_db(dir.path(), &old);
    {
        // ...and the event triggers already exist (installed by hand).
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&event_log_sql()).unwrap();
        assert!(Board::tickets_needs_migration(&conn).unwrap());
    }
    let mut board = Board::open(&path).unwrap();
    board
        .migrate_as(false, &[crate::board::changes::fixture()])
        .unwrap();
    assert!(!Board::tickets_needs_migration(board.conn()).unwrap());
    assert_event_log_objects(board.conn());
    let ddl: String = board
        .conn()
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'tickets'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(ddl.contains("'icebox'"));
    // The recreated triggers work and snapshot the ticket title.
    board
        .post_message("build-seed", None, "lead:seed", "after", &[])
        .unwrap();
    board
        .update_build_fields("seed", Some("waiting"), None, None, None, None)
        .unwrap();
    let rows = events(&board);
    assert_eq!(
        rows.iter().map(|e| e.source.as_str()).collect::<Vec<_>>(),
        ["message", "build_status"]
    );
    for e in &rows {
        assert_eq!(e.payload["ticket"]["title"], "Seeded ticket");
        assert_eq!(e.build_id.as_deref(), Some("bld_seed"));
    }
}

#[test]
fn prior_binary_writes_fire_the_triggers() {
    let dir = TempDir::new().unwrap();
    let path = fixture_db(dir.path(), PRE_HOOKS_FIXTURE);
    Board::open_with_checkouts(&path, false, &[crate::board::changes::fixture()]).unwrap();
    // A connection that never migrates runs an older binary's statements.
    let old = Connection::open(&path).unwrap();
    assert!(
        old.execute("UPDATE builds SET status='aborted'", [])
            .is_err()
    );
    let writer = Board::open(&path).unwrap();
    let raw = writer.conn();
    raw.execute(
        "INSERT INTO messages (channel_id, author, body, created_at) VALUES ('escalations', 'system', 'old', 'x')",
        [],
    )
    .unwrap();
    raw.execute(
        "UPDATE builds SET status = 'aborted' WHERE id = 'bld_seed'",
        [],
    )
    .unwrap();
    raw.execute(
        "UPDATE channels SET pinned_summary = 'NEEDS INPUT' WHERE id = 'general'",
        [],
    )
    .unwrap();
    let board = Board::open(&path).unwrap();
    let rows = events(&board);
    assert_eq!(
        rows.iter().map(|e| e.source.as_str()).collect::<Vec<_>>(),
        ["message", "build_status", "briefing"]
    );
    assert_eq!(rows[1].payload["to"], "aborted");
    assert_eq!(rows[2].payload["had_text"], json!(true));
}

#[test]
fn ensure_cursor_starts_from_now_and_resumes() {
    let (_d, mut board) = temp_board();
    board
        .post_message("general", None, "user", "a", &[])
        .unwrap();
    board
        .post_message("general", None, "user", "b", &[])
        .unwrap();
    let max = board.latest_event_id().unwrap();
    let c = board
        .ensure_hook_cursor_guarded("h", None)
        .unwrap()
        .unwrap();
    assert_eq!(c.last_event_id, max);
    assert_eq!(c.incarnation.len(), 32);
    board
        .post_message("general", None, "user", "c", &[])
        .unwrap();
    let again = board
        .ensure_hook_cursor_guarded("h", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        again, c,
        "an existing row (and its incarnation) is left alone"
    );
    let other = board
        .ensure_hook_cursor_guarded("o", None)
        .unwrap()
        .unwrap();
    assert_ne!(other.incarnation, c.incarnation);
    assert_eq!(other.last_event_id, max + 1);
}

#[test]
fn cursor_writes_check_the_incarnation() {
    let (_d, mut board) = temp_board();
    let c = board
        .ensure_hook_cursor_guarded("h", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        board
            .advance_hook_cursor_guarded("h", "stale", 5, None)
            .unwrap(),
        CursorWrite::Gone
    );
    assert_eq!(
        board
            .record_hook_success_guarded("h", "stale", 5, None)
            .unwrap(),
        CursorWrite::Gone
    );
    assert_eq!(
        board.get_hook_cursor("h").unwrap().unwrap().last_event_id,
        0
    );
    assert_eq!(
        board
            .advance_hook_cursor_guarded("h", &c.incarnation, 5, None)
            .unwrap(),
        CursorWrite::Written
    );
    // Never moves backwards.
    board
        .advance_hook_cursor_guarded("h", &c.incarnation, 3, None)
        .unwrap();
    assert_eq!(
        board.get_hook_cursor("h").unwrap().unwrap().last_event_id,
        5
    );
    assert_eq!(
        board
            .advance_hook_cursor_guarded("gone", "x", 1, None)
            .unwrap(),
        CursorWrite::Gone
    );
}

#[test]
fn retire_deletes_only_named_rows() {
    let (_d, mut board) = temp_board();
    let a = board
        .ensure_hook_cursor_guarded("a", None)
        .unwrap()
        .unwrap();
    let b = board
        .ensure_hook_cursor_guarded("b", None)
        .unwrap()
        .unwrap();
    board
        .ensure_hook_cursor_guarded("c", None)
        .unwrap()
        .unwrap();
    // Mismatched incarnation: nothing deleted.
    assert_eq!(
        board
            .retire_hook_cursors_guarded(&[("a".into(), Some("other".into()))], None)
            .unwrap(),
        Some(0)
    );
    assert!(board.get_hook_cursor("a").unwrap().is_some());
    assert_eq!(
        board
            .retire_hook_cursors_guarded(
                &[
                    ("a".into(), Some(a.incarnation.clone())),
                    ("c".into(), None),
                    ("missing".into(), None),
                ],
                None,
            )
            .unwrap(),
        Some(2)
    );
    let left = board.list_hook_cursors().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0], b, "other hooks' rows are untouched");
    assert_eq!(
        board.list_hook_cursor_identities().unwrap(),
        vec![("b".to_string(), b.incarnation)]
    );
}

#[test]
fn guarded_writes_are_refused_under_a_foreign_holder() {
    let (_d, mut board) = temp_board();
    hold_lease(&board, "me");
    let c = board
        .ensure_hook_cursor_guarded("h", Some("me"))
        .unwrap()
        .unwrap();
    hold_lease(&board, "someone-else");
    assert_eq!(
        board.ensure_hook_cursor_guarded("x", Some("me")).unwrap(),
        None
    );
    assert_eq!(
        board
            .advance_hook_cursor_guarded("h", &c.incarnation, 9, Some("me"))
            .unwrap(),
        CursorWrite::Refused
    );
    assert_eq!(
        board
            .record_hook_success_guarded("h", &c.incarnation, 9, Some("me"))
            .unwrap(),
        CursorWrite::Refused
    );
    let rec = HookFailureRecord {
        attempts: 1,
        failing_since: "s".into(),
        last_attempt_at: "s".into(),
        next_attempt_at: "s".into(),
        error: "e".into(),
        report: true,
    };
    assert_eq!(
        board
            .record_hook_failure_guarded("h", &c.incarnation, &rec, Some("me"))
            .unwrap(),
        CursorWrite::Refused
    );
    assert_eq!(
        board
            .retire_hook_cursors_guarded(&[("h".into(), None)], Some("me"))
            .unwrap(),
        None
    );
    assert_eq!(board.get_hook_cursor("h").unwrap().unwrap(), c);
}

#[test]
fn failure_and_recovery_notices_post_once_per_episode() {
    let (_d, mut board) = temp_board();
    let c = board
        .ensure_hook_cursor_guarded("h", None)
        .unwrap()
        .unwrap();
    let rec = |attempts, report| HookFailureRecord {
        attempts,
        failing_since: "2026-12-08T10:00:00+00:00".into(),
        last_attempt_at: "2026-12-08T10:05:00+00:00".into(),
        next_attempt_at: "2026-12-08T10:05:30+00:00".into(),
        error: "exit 1: @director boom".into(),
        report,
    };
    let inc = c.incarnation.clone();
    board
        .record_hook_failure_guarded("h", &inc, &rec(1, false), None)
        .unwrap();
    let esc = |b: &Board| {
        count(
            b,
            "SELECT COUNT(*) FROM messages WHERE channel_id = 'escalations'",
        )
    };
    let wakes = |b: &Board| {
        count(
            b,
            "SELECT COUNT(*) FROM wakes WHERE target = 'director' AND reason = 'hook_failing'",
        )
    };
    assert_eq!(esc(&board), 0);
    board
        .record_hook_failure_guarded("h", &inc, &rec(3, true), None)
        .unwrap();
    board
        .record_hook_failure_guarded("h", &inc, &rec(4, true), None)
        .unwrap();
    assert_eq!(esc(&board), 1, "one failure notice per episode");
    assert_eq!(wakes(&board), 1, "the failure notice wakes the Director");
    let mentions: String = board
        .conn()
        .query_row(
            "SELECT mentions_json FROM messages WHERE channel_id = 'escalations'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(mentions, "[]", "mentions are suppressed");
    let cur = board.get_hook_cursor("h").unwrap().unwrap();
    assert_eq!(cur.attempts, 4);
    assert!(cur.failure_reported);
    assert_eq!(
        cur.next_attempt_at.as_deref(),
        Some("2026-12-08T10:05:30+00:00")
    );
    // Recovery: one notice, no wake, episode cleared.
    let total_wakes = |b: &Board| count(b, "SELECT COUNT(*) FROM wakes");
    let w0 = total_wakes(&board);
    board
        .record_hook_success_guarded("h", &inc, 7, None)
        .unwrap();
    assert_eq!(esc(&board), 2);
    assert_eq!(total_wakes(&board), w0, "the recovery notice wakes no one");
    let cur = board.get_hook_cursor("h").unwrap().unwrap();
    assert_eq!(cur.last_event_id, 7);
    assert_eq!(cur.delivered, 1);
    assert_eq!(cur.attempts, 0);
    assert!(!cur.failure_reported);
    assert!(cur.failing_since.is_none() && cur.next_attempt_at.is_none());
    // A later success without a reported episode posts nothing.
    board
        .record_hook_success_guarded("h", &inc, 8, None)
        .unwrap();
    assert_eq!(esc(&board), 2);
}

#[test]
fn prune_respects_min_cursor_age_and_batch() {
    let (_d, mut board) = temp_board();
    let old = "2026-01-01T00:00:00.000Z";
    for i in 0..10 {
        board
            .conn()
            .execute(
                "INSERT INTO board_events (source, build_id, payload_json, created_at) VALUES ('message', NULL, '{}', ?1)",
                params![if i < 8 { old } else { "2999-01-01T00:00:00.000Z" }],
            )
            .unwrap();
    }
    let cutoff = event_ts(Utc::now() - ChronoDuration::hours(1));
    // No cursors: floor = MAX(id), the age rule keeps the two recent rows.
    assert_eq!(board.prune_board_events_batch(&cutoff, 3).unwrap(), 3);
    assert_eq!(board.prune_board_events_batch(&cutoff, 500).unwrap(), 5);
    assert_eq!(count(&board, "SELECT COUNT(*) FROM board_events"), 2);
    // A cursor holds the floor.
    for _ in 0..5 {
        board
            .conn()
            .execute(
                "INSERT INTO board_events (source, build_id, payload_json, created_at) VALUES ('message', NULL, '{}', ?1)",
                params![old],
            )
            .unwrap();
    }
    let c = board
        .ensure_hook_cursor_guarded("h", None)
        .unwrap()
        .unwrap();
    board
        .advance_hook_cursor_guarded("h", &c.incarnation, 12, None)
        .unwrap();
    // `c` started at MAX(id) = 15; it was advanced to max(15, 12) = 15. Pull it back by hand.
    board
        .conn()
        .execute("UPDATE hook_cursors SET last_event_id = 12", [])
        .unwrap();
    assert_eq!(board.prune_board_events_batch(&cutoff, 500).unwrap(), 2); // ids 11, 12
    let ids: Vec<i64> = events(&board).iter().map(|e| e.id).collect();
    assert_eq!(ids, vec![9, 10, 13, 14, 15]);
}
