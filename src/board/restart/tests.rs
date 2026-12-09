use rusqlite::params;
use tempfile::TempDir;

use super::*;
use crate::board::settings::settings_digest;

fn board() -> (TempDir, Board) {
    let tmp = TempDir::new().unwrap();
    let board = Board::open_and_init(&tmp.path().join("board.db")).unwrap();
    (tmp, board)
}

fn set_supervisor(board: &Board, holder: &str, expires_at: &str) {
    board
        .conn()
        .execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at)
             VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z')
             ON CONFLICT(resource) DO UPDATE SET holder = excluded.holder,
                 expires_at = excluded.expires_at",
            params![SUPERVISOR_LEASE, holder, expires_at],
        )
        .unwrap();
}

const FOREVER: &str = "9999-01-01T00:00:00Z";

fn rt(holder: &str, running: &str, on_disk: Option<&str>) -> SupervisorRuntime {
    SupervisorRuntime::new(holder, running, on_disk.map(str::to_string))
}

#[test]
fn runtime_round_trips_and_bad_rows_read_as_none() {
    let (_t, mut b) = board();
    assert_eq!(b.supervisor_runtime().unwrap(), None);
    set_supervisor(&b, "h1", FOREVER);
    let r = rt("h1", "2.0.0-beta.3", Some("2.0.0"));
    assert_eq!(
        b.init_supervisor_runtime("h1", &r).unwrap(),
        Guarded::Done(0)
    );
    assert_eq!(b.supervisor_runtime().unwrap(), Some(r));
    let row = b.get_setting(SUPERVISOR_RUNTIME_KEY).unwrap().unwrap();
    assert_eq!(row.source, "detected");

    b.set_setting(SUPERVISOR_RUNTIME_KEY, "{not json", "user")
        .unwrap();
    assert_eq!(b.supervisor_runtime().unwrap(), None);
    b.set_setting(
        SUPERVISOR_RUNTIME_KEY,
        r#"{"v":2,"holder":"h1","running_version":"1.0.0","on_disk_version":null,"checked_at":"x"}"#,
        "user",
    )
    .unwrap();
    assert_eq!(b.supervisor_runtime().unwrap(), None);
    b.set_setting(RESTART_REQUEST_KEY, "[]", "user").unwrap();
    assert_eq!(b.restart_request().unwrap(), None);
}

#[test]
fn restart_ready_uses_semver_ordering() {
    let ready = |running: &str, on_disk: Option<&str>| {
        rt("h", running, on_disk)
            .restart_ready()
            .map(str::to_string)
    };
    assert_eq!(
        ready("2.0.0-beta.3", Some("2.0.0-beta.10")).as_deref(),
        Some("2.0.0-beta.10")
    );
    assert_eq!(
        ready("2.0.0-beta.10", Some("2.0.0")).as_deref(),
        Some("2.0.0")
    );
    assert_eq!(ready("2.0.0-beta.10", Some("2.0.0-beta.3")), None);
    assert_eq!(ready("2.0.0", Some("2.0.0")), None);
    assert_eq!(ready("2.0.0", Some("garbage")), None);
    assert_eq!(ready("garbage", Some("2.0.0")), None);
    assert_eq!(ready("2.0.0", None), None);
}

#[test]
fn guarded_writes_are_fenced_for_a_foreign_holder() {
    let (_t, mut b) = board();
    set_supervisor(&b, "other", FOREVER);
    let r = rt("h1", "1.0.0", None);
    assert!(b.init_supervisor_runtime("h1", &r).unwrap().is_fenced());
    assert!(b.put_supervisor_runtime("h1", &r).unwrap().is_fenced());
    assert!(b.clear_restart_request_for("h1").unwrap().is_fenced());
    assert_eq!(b.supervisor_runtime().unwrap(), None);
}

#[test]
fn init_clears_only_stale_incarnations() {
    let (_t, mut b) = board();
    set_supervisor(&b, "old", FOREVER);
    b.request_restart(RestartMode::WhenIdle, "director", "upgraded")
        .unwrap()
        .unwrap();
    // The same incarnation keeps its request.
    let r = rt("old", "1.0.0", None);
    assert_eq!(
        b.init_supervisor_runtime("old", &r).unwrap(),
        Guarded::Done(0)
    );
    assert!(b.restart_request().unwrap().is_some());
    // A new incarnation clears it.
    set_supervisor(&b, "new", FOREVER);
    let r = rt("new", "1.0.0", None);
    assert_eq!(
        b.init_supervisor_runtime("new", &r).unwrap(),
        Guarded::Done(1)
    );
    assert_eq!(b.restart_request().unwrap(), None);
    // An unparseable request is stale too.
    b.set_setting(RESTART_REQUEST_KEY, "{bad", "user").unwrap();
    assert_eq!(
        b.init_supervisor_runtime("new", &r).unwrap(),
        Guarded::Done(1)
    );
    assert!(b.get_setting(RESTART_REQUEST_KEY).unwrap().is_none());
}

#[test]
fn request_restart_needs_a_live_lease() {
    let (_t, mut b) = board();
    assert_eq!(
        b.request_restart(RestartMode::Now, "user", "x").unwrap(),
        None
    );
    set_supervisor(&b, "h1", "2000-01-01T00:00:00Z");
    assert_eq!(
        b.request_restart(RestartMode::Now, "user", "x").unwrap(),
        None
    );
    assert_eq!(b.restart_request().unwrap(), None);
}

#[test]
fn request_overwrite_returns_previous_and_cancel_clears() {
    let (_t, mut b) = board();
    set_supervisor(&b, "h1", FOREVER);
    let (first, prev) = b
        .request_restart(RestartMode::WhenIdle, "director", "upgraded to 2.0.0")
        .unwrap()
        .unwrap();
    assert_eq!(prev, None);
    assert_eq!(first.incarnation, "h1");
    assert_eq!(first.mode, RestartMode::WhenIdle);
    let row = b.get_setting(RESTART_REQUEST_KEY).unwrap().unwrap();
    assert_eq!(row.source, "set");
    assert_eq!(row.set_by.as_deref(), Some("director"));
    assert!(row.value.contains(r#""mode":"when_idle""#));

    let (second, prev) = b
        .request_restart(RestartMode::Now, "user", "manual restart")
        .unwrap()
        .unwrap();
    assert_eq!(prev, Some(first));
    assert_eq!(b.restart_request().unwrap(), Some(second.clone()));

    // A foreign holder's clear leaves it alone; ours removes it.
    assert_eq!(
        b.clear_restart_request_for("h1").unwrap(),
        Guarded::Done(true)
    );
    assert_eq!(
        b.clear_restart_request_for("h1").unwrap(),
        Guarded::Done(false)
    );
    b.request_restart(RestartMode::Now, "user", "again")
        .unwrap()
        .unwrap();
    assert_eq!(
        b.cancel_restart_request().unwrap().map(|r| r.reason),
        Some("again".to_string())
    );
    assert_eq!(b.cancel_restart_request().unwrap(), None);
}

#[test]
fn clear_for_ignores_another_incarnations_request() {
    let (_t, mut b) = board();
    set_supervisor(&b, "h1", FOREVER);
    b.request_restart(RestartMode::Now, "user", "x")
        .unwrap()
        .unwrap();
    // The lease moves to h2 (e.g. a takeover); h2's clear must not delete h1's request.
    set_supervisor(&b, "h2", FOREVER);
    assert_eq!(
        b.clear_restart_request_for("h2").unwrap(),
        Guarded::Done(false)
    );
    assert!(b.restart_request().unwrap().is_some());
}

#[test]
fn settings_digest_tracks_restart_rows() {
    let (_t, mut b) = board();
    set_supervisor(&b, "h1", FOREVER);
    let d0 = settings_digest(b.conn()).unwrap();
    b.init_supervisor_runtime("h1", &rt("h1", "1.0.0", None))
        .unwrap();
    let d1 = settings_digest(b.conn()).unwrap();
    assert_ne!(d0, d1);
    b.request_restart(RestartMode::WhenIdle, "director", "x")
        .unwrap();
    let d2 = settings_digest(b.conn()).unwrap();
    assert_ne!(d1, d2);
    b.cancel_restart_request().unwrap();
    assert_ne!(d2, settings_digest(b.conn()).unwrap());
}

fn set_build_status(b: &Board, slug: &str, status: &str) {
    b.conn()
        .execute(
            "UPDATE builds SET status = ?2 WHERE slug = ?1",
            params![slug, status],
        )
        .unwrap();
}

fn set_ticket_status(b: &Board, id: &str, status: &str) {
    b.conn()
        .execute(
            "UPDATE tickets SET status = ?2 WHERE id = ?1",
            params![id, status],
        )
        .unwrap();
}

#[test]
fn terminal_build_events_trigger() {
    let (_t, mut b) = board();
    let base = b.latest_event_id().unwrap();
    // Baseline: nothing new, cursor preserved even for an empty range.
    assert_eq!(b.terminal_build_events_after(base).unwrap(), (base, false));
    assert_eq!(
        b.terminal_build_events_after(10_000).unwrap(),
        (10_000, false)
    );

    // A message post advances the cursor without triggering.
    b.post_message("general", None, "user", "hello", &[])
        .unwrap();
    let (c1, hit) = b.terminal_build_events_after(base).unwrap();
    assert!(c1 > base);
    assert!(!hit);

    b.create_build("zero", None, "main", "ab/zero", "/tmp/zero", None, 10)
        .unwrap();
    b.create_build("feat", None, "main", "ab/feat", "/tmp/feat", None, 10)
        .unwrap();
    let (c2, hit) = b.terminal_build_events_after(c1).unwrap();
    assert!(!hit, "build creation is not terminal");
    set_build_status(&b, "feat", "blocked");
    let (c3, hit) = b.terminal_build_events_after(c2).unwrap();
    assert!(!hit, "a non-terminal status change does not trigger");

    // Zero-diff completion: aborted with no `build_finalizations` row.
    set_build_status(&b, "zero", "aborted");
    let (c4, hit) = b.terminal_build_events_after(c3).unwrap();
    assert!(hit);
    let n: i64 = b
        .conn()
        .query_row("SELECT COUNT(*) FROM build_finalizations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
    assert_eq!(b.terminal_build_events_after(c4).unwrap(), (c4, false));

    set_build_status(&b, "feat", "merged");
    let (c5, hit) = b.terminal_build_events_after(c4).unwrap();
    assert!(hit);
    assert!(c5 > c4);
}

#[test]
fn upgrade_ticket_fingerprint_tracks_closed_upgrade_tickets() {
    let (_t, mut b) = board();
    let empty = b.closed_upgrade_tickets_fingerprint().unwrap();
    assert_eq!(empty, "");
    let up = b
        .create_ticket("Upgrade Autobuild to 9.9.9", "", "ready", "main")
        .unwrap();
    let skills = b
        .create_ticket("Upgrade Autobuild skills to 9.9.9", "", "ready", "main")
        .unwrap();
    let other = b
        .create_ticket("Fix the widget", "", "ready", "main")
        .unwrap();
    assert_eq!(b.closed_upgrade_tickets_fingerprint().unwrap(), empty);

    let cursor = b.latest_event_id().unwrap();
    set_ticket_status(&b, &other.id, "done");
    assert_eq!(b.closed_upgrade_tickets_fingerprint().unwrap(), empty);

    set_ticket_status(&b, &up.id, "done");
    let f1 = b.closed_upgrade_tickets_fingerprint().unwrap();
    assert_eq!(f1, up.id);
    // No build changed: the event trigger alone would miss this.
    assert!(!b.terminal_build_events_after(cursor).unwrap().1);

    set_ticket_status(&b, &skills.id, "closed");
    let f2 = b.closed_upgrade_tickets_fingerprint().unwrap();
    assert_ne!(f1, f2);
    let mut ids = [up.id.clone(), skills.id.clone()];
    ids.sort();
    assert_eq!(f2, ids.join(","));
    assert_eq!(f2, b.closed_upgrade_tickets_fingerprint().unwrap());
}
