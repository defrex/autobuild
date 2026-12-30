//! Board side of command hooks (runtime.md §1 "Command hooks", ADR 020): the trigger-fed
//! `board_events` journal, explicit event rows, and the `hook_cursors` delivery state.
//!
//! Every journal row carries a complete event-time snapshot in `payload_json`, written in the
//! same transaction as the change it observes, so delivery never reads `builds`, `tickets`,
//! `messages` or `channels`.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use uuid::Uuid;

use super::lifecycle::supervisor_guard_tx;
use super::{Board, PostOptions};

/// Names of the event-journal triggers. `Board::migrate` drops them first and recreates them
/// last, so no table rebuild in between runs under a trigger that references the rebuilt table.
pub(crate) const EVENT_TRIGGER_NAMES: &[&str] = &[
    "trg_board_events_messages_v4",
    "trg_board_events_builds_insert_v4",
    "trg_board_events_builds_update_v4",
    "trg_board_events_briefing_v4",
];

/// Index on `board_events(created_at)` (retention).
pub(crate) const EVENT_CREATED_INDEX: &str = "idx_board_events_created";

/// Characters of a message body kept in a `message` event payload.
pub const MESSAGE_BODY_CAP: usize = 65_536;

/// Wake reason of the hook failure notice in `#escalations`.
pub const HOOK_FAILING_REASON: &str = "hook_failing";

/// The journal timestamp format (UTC, millisecond RFC 3339), shared by the SQL triggers and the
/// Rust-written rows so `created_at` compares as text.
pub const EVENT_TS_SQL: &str = "strftime('%Y-%m-%dT%H:%M:%fZ','now')";

/// [`EVENT_TS_SQL`]'s format for a Rust instant.
pub fn event_ts(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// `json_object` arguments of the build reference fragment for the row alias `x`: the build's
/// identity and its ticket (with the title as of the event).
fn build_ref_sql(x: &str) -> String {
    format!(
        "'build', json(CASE WHEN {x}.id IS NULL THEN NULL ELSE json_object('id', {x}.id, 'slug', {x}.slug, 'ticket_id', {x}.ticket_id, 'completion_mode', {x}.completion_mode, 'change_count', (SELECT count(*) FROM changes WHERE build_id={x}.id), 'branch', {x}.branch, 'target_branch', {x}.target_branch) END), \
         'ticket', json(CASE WHEN {x}.ticket_id IS NULL THEN NULL ELSE json_object('id', {x}.ticket_id, 'source_id',(SELECT source_id FROM tickets WHERE id={x}.ticket_id),'canonical_id',(SELECT canonical_id FROM tickets WHERE id={x}.ticket_id),'title', (SELECT title FROM tickets WHERE id = {x}.ticket_id)) END)"
    )
}

/// The event-journal tables, index and triggers (all idempotent). Run last in `Board::migrate`.
pub(crate) fn event_log_sql() -> String {
    let ts = EVENT_TS_SQL;
    let cap = MESSAGE_BODY_CAP;
    let b_msg = build_ref_sql("b");
    let b_new = build_ref_sql("NEW")
        .replace(
            "NEW.branch",
            "(SELECT branch FROM build_compat WHERE id=NEW.id)",
        )
        .replace(
            "NEW.target_branch",
            "(SELECT target_branch FROM build_compat WHERE id=NEW.id)",
        );
    format!(
        "CREATE TABLE IF NOT EXISTS board_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    source TEXT NOT NULL,
    build_id TEXT,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS hook_cursors (
    hook TEXT PRIMARY KEY,
    incarnation TEXT NOT NULL,
    last_event_id INTEGER NOT NULL,
    delivered INTEGER NOT NULL DEFAULT 0,
    last_success_at TEXT,
    last_attempt_at TEXT,
    next_attempt_at TEXT,
    failing_since TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    failure_reported INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS {EVENT_CREATED_INDEX} ON board_events(created_at);
CREATE TRIGGER IF NOT EXISTS trg_board_events_messages_v4 AFTER INSERT ON messages
BEGIN
    INSERT INTO board_events (source, build_id, payload_json, created_at)
    SELECT 'message', b.id, json_object(
        'message_id', NEW.id,
        'channel', NEW.channel_id,
        'thread_id', NEW.thread_id,
        'author', NEW.author,
        'mentions', json(CASE WHEN json_valid(NEW.mentions_json) THEN NEW.mentions_json ELSE '[]' END),
        'created_at', NEW.created_at,
        'body', substr(NEW.body, 1, {cap}),
        'body_truncated', json(CASE WHEN length(NEW.body) > {cap} THEN 'true' ELSE 'false' END),
        {b_msg}), {ts}
    FROM (SELECT 1) LEFT JOIN build_compat b
        ON b.id = (SELECT c.build_id FROM channels c WHERE c.id = NEW.channel_id);
END;
CREATE TRIGGER IF NOT EXISTS trg_board_events_builds_insert_v4 AFTER INSERT ON builds
BEGIN
    INSERT INTO board_events (source, build_id, payload_json, created_at)
    VALUES ('build_insert', NEW.id, json_object(
        {b_new},
        'status', NEW.status,
        'stage', NEW.stage,
        'summary', NEW.summary,
        'blocked_reason', NEW.blocked_reason), {ts});
END;
CREATE TRIGGER IF NOT EXISTS trg_board_events_builds_update_v4 AFTER UPDATE OF status, stage ON builds
BEGIN
    INSERT INTO board_events (source, build_id, payload_json, created_at)
    SELECT 'build_stage', NEW.id, json_object(
        {b_new},
        'from', OLD.stage,
        'to', NEW.stage,
        'status', NEW.status,
        'prev_status', OLD.status,
        'summary', NEW.summary), {ts}
    WHERE OLD.stage IS NOT NEW.stage;
    INSERT INTO board_events (source, build_id, payload_json, created_at)
    SELECT 'build_status', NEW.id, json_object(
        {b_new},
        'from', OLD.status,
        'to', NEW.status,
        'stage', NEW.stage,
        'prev_stage', OLD.stage,
        'summary', NEW.summary,
        'blocked_reason', NEW.blocked_reason), {ts}
    WHERE OLD.status IS NOT NEW.status;
END;
CREATE TRIGGER IF NOT EXISTS trg_board_events_briefing_v4 AFTER UPDATE OF pinned_summary ON channels
WHEN (NEW.id = 'general' OR NEW.kind='custom') AND OLD.pinned_summary IS NOT NEW.pinned_summary
BEGIN
    INSERT INTO board_events (source, build_id, payload_json, created_at)
    VALUES ('briefing', NULL, json_object(
        'channel', NEW.id,'text', NEW.pinned_summary,
        'had_text', json(CASE WHEN OLD.pinned_summary IS NOT NULL AND trim(OLD.pinned_summary) <> '' THEN 'true' ELSE 'false' END)), {ts});
END;
"
    )
}

/// Drops every event trigger (first statement of `Board::migrate`'s transaction).
pub(crate) fn drop_event_triggers_tx(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "DROP TRIGGER IF EXISTS trg_board_events_briefing_v1;
 DROP TRIGGER IF EXISTS trg_board_events_messages_v1;
 DROP TRIGGER IF EXISTS trg_board_events_builds_insert_v1;
 DROP TRIGGER IF EXISTS trg_board_events_builds_update_v1;",
    )?;
    for name in EVENT_TRIGGER_NAMES {
        for version in ["v2", "v3"] {
            tx.execute(
                &format!("DROP TRIGGER IF EXISTS {}", name.replace("v4", version)),
                [],
            )?;
        }
        tx.execute(&format!("DROP TRIGGER IF EXISTS {name}"), [])
            .with_context(|| format!("failed to drop trigger `{name}`"))?;
    }
    Ok(())
}

/// Creates the journal objects (last statements of `Board::migrate`'s transaction).
pub(crate) fn create_event_log_tx(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(&event_log_sql())
        .context("failed to create the board event journal")?;
    let has_incarnation: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('hook_cursors') WHERE name = 'incarnation')",
        [],
        |r| r.get(0),
    )?;
    if !has_incarnation {
        // A cursor without an incarnation can never match a worker's checks; rows get a blank
        // token and are resumed by name only through the startup inventory.
        tx.execute(
            "ALTER TABLE hook_cursors ADD COLUMN incarnation TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    Ok(())
}

/// Whether every journal object exists (part of `Board::schema_is_current`).
pub(crate) fn event_log_is_current(conn: &Connection) -> Result<bool> {
    let present = |kind: &str, name: &str| -> Result<bool> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = ?1 AND name = ?2)",
            params![kind, name],
            |r| r.get(0),
        )?)
    };
    if !present("table", "board_events")? || !present("table", "hook_cursors")? {
        return Ok(false);
    }
    if !present("index", EVENT_CREATED_INDEX)? {
        return Ok(false);
    }
    for name in EVENT_TRIGGER_NAMES {
        if !present("trigger", name)? {
            return Ok(false);
        }
    }
    let has_incarnation: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('hook_cursors') WHERE name = 'incarnation')",
        [],
        |r| r.get(0),
    )?;
    Ok(has_incarnation)
}

/// Explicit (non-trigger) journal sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplicitEventSource {
    BuildOrphaned,
    DirectorFailover,
    DirectorGaveUp,
}

impl ExplicitEventSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BuildOrphaned => "build_orphaned",
            Self::DirectorFailover => "director_failover",
            Self::DirectorGaveUp => "director_gave_up",
        }
    }
}

/// One `board_events` row.
#[derive(Debug, Clone, PartialEq)]
pub struct BoardEvent {
    pub id: i64,
    pub source: String,
    pub build_id: Option<String>,
    /// The parsed snapshot (`Null` when the stored text is not JSON).
    pub payload: serde_json::Value,
    pub created_at: String,
}

/// One `hook_cursors` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookCursor {
    pub hook: String,
    pub incarnation: String,
    pub last_event_id: i64,
    pub delivered: i64,
    pub last_success_at: Option<String>,
    pub last_attempt_at: Option<String>,
    pub next_attempt_at: Option<String>,
    pub failing_since: Option<String>,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub failure_reported: bool,
    pub created_at: String,
    pub updated_at: String,
}

fn row_to_cursor(r: &rusqlite::Row<'_>) -> rusqlite::Result<HookCursor> {
    Ok(HookCursor {
        hook: r.get("hook")?,
        incarnation: r.get("incarnation")?,
        last_event_id: r.get("last_event_id")?,
        delivered: r.get("delivered")?,
        last_success_at: r.get("last_success_at")?,
        last_attempt_at: r.get("last_attempt_at")?,
        next_attempt_at: r.get("next_attempt_at")?,
        failing_since: r.get("failing_since")?,
        attempts: r.get("attempts")?,
        last_error: r.get("last_error")?,
        failure_reported: r.get::<_, i64>("failure_reported")? != 0,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
    })
}

/// Outcome of a guarded, incarnation-checked cursor write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorWrite {
    Written,
    /// No row with this hook and incarnation: it was retired or replaced under the worker.
    Gone,
    /// The supervisor lease is held by someone else.
    Refused,
}

/// A failed delivery attempt to persist (UTC, RFC 3339).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookFailureRecord {
    pub attempts: i64,
    pub failing_since: String,
    pub last_attempt_at: String,
    pub next_attempt_at: String,
    pub error: String,
    /// Post the once-per-episode failure notice (deduplicated by `failure_reported`).
    pub report: bool,
}

/// Body of the hook failure notice.
pub fn hook_failure_notice(hook: &str, attempts: i64, failing_since: &str, error: &str) -> String {
    let mut body = format!(
        "Hook `{hook}` has been failing since {failing_since} ({attempts} attempts); delivery is paused on the same event and keeps retrying. Check `ab status` and `.autobuild/hooks/{hook}.log`."
    );
    let error = error.trim();
    if !error.is_empty() {
        body.push_str(&format!("\n\n```\n{}\n```", error.replace("```", "'''")));
    }
    body
}

/// Body of the hook recovery notice.
pub fn hook_recovery_notice(hook: &str) -> String {
    format!("Hook `{hook}` recovered; delivery resumed with no lost events.")
}

fn now_ts() -> String {
    Utc::now().to_rfc3339()
}

impl Board {
    /// Appends an explicit journal row inside the caller's transaction.
    pub(crate) fn record_event_tx(
        tx: &Transaction<'_>,
        source: ExplicitEventSource,
        build_id: Option<&str>,
        payload: &serde_json::Value,
    ) -> Result<i64> {
        tx.execute(
            "INSERT INTO board_events (source, build_id, payload_json, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                source.as_str(),
                build_id,
                serde_json::to_string(payload)?,
                event_ts(Utc::now())
            ],
        )?;
        Ok(tx.last_insert_rowid())
    }

    /// `MAX(board_events.id)`, `0` when empty.
    pub fn latest_event_id(&self) -> Result<i64> {
        Ok(self
            .conn()
            .query_row("SELECT COALESCE(MAX(id), 0) FROM board_events", [], |r| {
                r.get(0)
            })?)
    }

    /// Journal rows with `id > after`, in id order.
    pub fn list_events_after(&self, after: i64, limit: usize) -> Result<Vec<BoardEvent>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, source, build_id, payload_json, created_at FROM board_events
             WHERE id > ?1 ORDER BY id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![after, limit as i64], |r| {
            let raw: String = r.get(3)?;
            Ok(BoardEvent {
                id: r.get(0)?,
                source: r.get(1)?,
                build_id: r.get(2)?,
                payload: serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null),
                created_at: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_hook_cursor(&self, hook: &str) -> Result<Option<HookCursor>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT * FROM hook_cursors WHERE hook = ?1",
                params![hook],
                row_to_cursor,
            )
            .optional()?)
    }

    /// Every cursor row, by hook name.
    pub fn list_hook_cursors(&self) -> Result<Vec<HookCursor>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT * FROM hook_cursors ORDER BY hook")?;
        let rows = stmt.query_map([], row_to_cursor)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// `(hook, incarnation)` of every cursor row (the housekeeper's startup inventory).
    pub fn list_hook_cursor_identities(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT hook, incarnation FROM hook_cursors ORDER BY hook")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Returns `hook`'s cursor, inserting it at `MAX(board_events.id)` (start from now) with a
    /// fresh incarnation when missing. `None` when the guard refused the write.
    pub fn ensure_hook_cursor_guarded(
        &mut self,
        hook: &str,
        holder: Option<&str>,
    ) -> Result<Option<HookCursor>> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, holder)? {
            return Ok(None);
        }
        let now = now_ts();
        tx.execute(
            "INSERT OR IGNORE INTO hook_cursors (hook, incarnation, last_event_id, created_at, updated_at)
             VALUES (?1, ?2, (SELECT COALESCE(MAX(id), 0) FROM board_events), ?3, ?3)",
            params![hook, Uuid::new_v4().simple().to_string(), now],
        )?;
        let row = tx.query_row(
            "SELECT * FROM hook_cursors WHERE hook = ?1",
            params![hook],
            row_to_cursor,
        )?;
        tx.commit()?;
        Ok(Some(row))
    }

    /// Moves `hook`'s cursor forward to `to_id` (filtered-out rows), checked by incarnation.
    pub fn advance_hook_cursor_guarded(
        &mut self,
        hook: &str,
        incarnation: &str,
        to_id: i64,
        holder: Option<&str>,
    ) -> Result<CursorWrite> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, holder)? {
            return Ok(CursorWrite::Refused);
        }
        let n = tx.execute(
            "UPDATE hook_cursors SET last_event_id = MAX(last_event_id, ?3), updated_at = ?4
             WHERE hook = ?1 AND incarnation = ?2",
            params![hook, incarnation, to_id, now_ts()],
        )?;
        tx.commit()?;
        Ok(if n == 0 {
            CursorWrite::Gone
        } else {
            CursorWrite::Written
        })
    }

    /// Records a successful delivery of `event_id`: advances the cursor, counts it, clears the
    /// failure episode, and (when the episode had been reported) posts one recovery notice that
    /// wakes no one, all in one guarded transaction.
    pub fn record_hook_success_guarded(
        &mut self,
        hook: &str,
        incarnation: &str,
        event_id: i64,
        holder: Option<&str>,
    ) -> Result<CursorWrite> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, holder)? {
            return Ok(CursorWrite::Refused);
        }
        let reported: Option<i64> = tx
            .query_row(
                "SELECT failure_reported FROM hook_cursors WHERE hook = ?1 AND incarnation = ?2",
                params![hook, incarnation],
                |r| r.get(0),
            )
            .optional()?;
        let Some(reported) = reported else {
            return Ok(CursorWrite::Gone);
        };
        let now = now_ts();
        tx.execute(
            "UPDATE hook_cursors SET
                 last_event_id = MAX(last_event_id, ?3), delivered = delivered + 1,
                 last_success_at = ?4, last_attempt_at = ?4, next_attempt_at = NULL,
                 failing_since = NULL, attempts = 0, last_error = NULL, failure_reported = 0,
                 updated_at = ?4
             WHERE hook = ?1 AND incarnation = ?2",
            params![hook, incarnation, event_id, now],
        )?;
        if reported != 0 {
            Self::insert_message_tx(
                &tx,
                "escalations",
                None,
                "system",
                &hook_recovery_notice(hook),
                &[],
                PostOptions {
                    suppress_mentions: true,
                    suppress_director_wake: true,
                    ..PostOptions::default()
                },
            )?;
        }
        tx.commit()?;
        Ok(CursorWrite::Written)
    }

    /// Persists a failed delivery attempt. With `report`, the first such call of an episode also
    /// posts the failure notice to `#escalations` (mentions suppressed, default Director wake with
    /// reason `hook_failing`) and sets `failure_reported`, in the same transaction.
    pub fn record_hook_failure_guarded(
        &mut self,
        hook: &str,
        incarnation: &str,
        rec: &HookFailureRecord,
        holder: Option<&str>,
    ) -> Result<CursorWrite> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, holder)? {
            return Ok(CursorWrite::Refused);
        }
        let reported: Option<i64> = tx
            .query_row(
                "SELECT failure_reported FROM hook_cursors WHERE hook = ?1 AND incarnation = ?2",
                params![hook, incarnation],
                |r| r.get(0),
            )
            .optional()?;
        let Some(reported) = reported else {
            return Ok(CursorWrite::Gone);
        };
        let post = rec.report && reported == 0;
        tx.execute(
            "UPDATE hook_cursors SET
                 attempts = ?3, failing_since = ?4, last_attempt_at = ?5, next_attempt_at = ?6,
                 last_error = ?7, failure_reported = MAX(failure_reported, ?8), updated_at = ?9
             WHERE hook = ?1 AND incarnation = ?2",
            params![
                hook,
                incarnation,
                rec.attempts,
                rec.failing_since,
                rec.last_attempt_at,
                rec.next_attempt_at,
                rec.error,
                i64::from(post),
                now_ts()
            ],
        )?;
        if post {
            Self::insert_message_tx(
                &tx,
                "escalations",
                None,
                "system",
                &hook_failure_notice(hook, rec.attempts, &rec.failing_since, &rec.error),
                &[],
                PostOptions {
                    suppress_mentions: true,
                    director_wake_reason: Some(HOOK_FAILING_REASON),
                    ..PostOptions::default()
                },
            )?;
        }
        tx.commit()?;
        Ok(CursorWrite::Written)
    }

    /// Deletes exactly the named cursor rows in one guarded transaction: per target,
    /// `hook = name AND (incarnation IS NULL OR incarnation = target)`. Never touches another
    /// hook's row. `None` when the guard refused (nothing deleted).
    pub fn retire_hook_cursors_guarded(
        &mut self,
        targets: &[(String, Option<String>)],
        holder: Option<&str>,
    ) -> Result<Option<usize>> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, holder)? {
            return Ok(None);
        }
        let mut deleted = 0;
        for (name, incarnation) in targets {
            deleted += tx.execute(
                "DELETE FROM hook_cursors WHERE hook = ?1 AND (?2 IS NULL OR incarnation = ?2)",
                params![name, incarnation],
            )?;
        }
        tx.commit()?;
        Ok(Some(deleted))
    }

    /// Deletes up to `batch` journal rows that every cursor has passed (`id <= floor`, where
    /// `floor` is the minimum cursor or `MAX(id)` with no cursors) and that are older than
    /// `cutoff` (an [`event_ts`] string). Returns the number of rows deleted.
    pub fn prune_board_events_batch(&mut self, cutoff: &str, batch: usize) -> Result<usize> {
        let tx = self.write_tx()?;
        let n = tx.execute(
            "DELETE FROM board_events WHERE id IN (
                 SELECT id FROM board_events
                 WHERE id <= COALESCE((SELECT MIN(last_event_id) FROM hook_cursors),
                                      (SELECT MAX(id) FROM board_events))
                   AND created_at < ?1
                 ORDER BY id LIMIT ?2)",
            params![cutoff, batch as i64],
        )?;
        tx.commit()?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests;
