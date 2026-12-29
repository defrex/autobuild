//! `board_settings`: install-level key/value preferences (docs/design/board.md §2).
//!
//! The display timezone records its source. Board identity is bound during admission.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use super::{Board, now_rfc3339};
use crate::fnv::Fnv1a128;
use crate::timezone::{DISPLAY_TIMEZONE_KEY, DisplayTimezone, ZoneSource, parse_zone};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BoardSetting {
    pub key: String,
    pub value: String,
    pub source: String,
    pub set_by: Option<String>,
    pub updated_at: String,
}

fn settings_table_exists(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'board_settings')",
        [],
        |r| r.get(0),
    )?)
}

/// FNV digest of every `board_settings` row in key order; 0 when the table is missing.
pub(crate) fn settings_digest(conn: &Connection) -> Result<u128> {
    if !settings_table_exists(conn)? {
        return Ok(0);
    }
    let mut h = Fnv1a128::new();
    let mut stmt = conn.prepare(
        "SELECT key, value, source, set_by, updated_at FROM board_settings ORDER BY key ASC",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        h.hash_str(&row.get::<_, String>(0)?);
        h.hash_str(&row.get::<_, String>(1)?);
        h.hash_str(&row.get::<_, String>(2)?);
        h.hash_opt_str(row.get::<_, Option<String>>(3)?.as_deref());
        h.hash_str(&row.get::<_, String>(4)?);
    }
    Ok(h.finish())
}

impl Board {
    /// Reads one setting. `None` when unset or when the table does not exist yet (an unmigrated
    /// `Board::open`), so reads never fail on an older Board.
    pub fn get_setting(&self, key: &str) -> Result<Option<BoardSetting>> {
        if !settings_table_exists(self.conn())? {
            return Ok(None);
        }
        Ok(self
            .conn()
            .query_row(
                "SELECT key, value, source, set_by, updated_at FROM board_settings WHERE key = ?1",
                params![key],
                |r| {
                    Ok(BoardSetting {
                        key: r.get(0)?,
                        value: r.get(1)?,
                        source: r.get(2)?,
                        set_by: r.get(3)?,
                        updated_at: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    /// Stores `value` as `detected` only if `key` is unset. Returns whether it inserted.
    pub fn seed_setting(&mut self, key: &str, value: &str) -> Result<bool> {
        let tx = self.write_tx()?;
        let n = tx.execute(
            "INSERT OR IGNORE INTO board_settings (key, value, source, set_by, updated_at)
             VALUES (?1, ?2, 'detected', NULL, ?3)",
            params![key, value, now_rfc3339()],
        )?;
        tx.commit()?;
        Ok(n > 0)
    }

    /// Stores `value` as `set` by `set_by`, replacing any previous value.
    pub fn set_setting(&mut self, key: &str, value: &str, set_by: &str) -> Result<BoardSetting> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        tx.execute(
            "INSERT INTO board_settings (key, value, source, set_by, updated_at)
             VALUES (?1, ?2, 'set', ?3, ?4)
             ON CONFLICT(key) DO UPDATE SET
                 value = excluded.value,
                 source = excluded.source,
                 set_by = excluded.set_by,
                 updated_at = excluded.updated_at",
            params![key, value, set_by, now],
        )?;
        tx.commit()?;
        Ok(BoardSetting {
            key: key.to_string(),
            value: value.to_string(),
            source: "set".to_string(),
            set_by: Some(set_by.to_string()),
            updated_at: now,
        })
    }

    /// The effective display zone. A missing row, or a stored name this build cannot parse,
    /// resolves to UTC with source [`ZoneSource::Unset`] (never the host's zone).
    pub fn display_timezone(&self) -> Result<DisplayTimezone> {
        let Some(row) = self.get_setting(DISPLAY_TIMEZONE_KEY)? else {
            return Ok(DisplayTimezone::unset());
        };
        let Ok(tz) = parse_zone(&row.value) else {
            return Ok(DisplayTimezone::unset());
        };
        Ok(DisplayTimezone {
            tz,
            source: ZoneSource::from_stored(&row.source),
            set_by: row.set_by,
            updated_at: Some(row.updated_at),
        })
    }
}

pub(crate) fn read_identity(conn: &Connection) -> Result<Option<crate::context::Identity>> {
    if !settings_table_exists(conn)? {
        return Ok(None);
    }
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM board_settings WHERE key='board_identity'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw.map(|s| serde_json::from_str(&s)).transpose()?)
}
impl Board {
    pub(crate) fn bind(
        &mut self,
        old: Option<&crate::context::Identity>,
        next: &crate::context::Identity,
    ) -> Result<()> {
        let tx = self.write_tx()?;
        anyhow::ensure!(
            read_identity(&tx)?.as_ref() == old,
            "Board identity changed during startup"
        );
        if old != Some(next) {
            tx.execute(
                "INSERT OR REPLACE INTO board_settings (key,value,source,updated_at)
                 VALUES ('board_identity',?1,'detected',?2)",
                params![serde_json::to_string(next)?, now_rfc3339()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono_tz::Tz;
    use tempfile::TempDir;

    use super::*;

    fn temp_board() -> (TempDir, Board) {
        let dir = TempDir::new().unwrap();
        let board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        (dir, board)
    }

    #[test]
    fn bind_waits_for_writer_and_bound_open_waits_for_exclusive_lock() {
        use std::{thread, time::Duration};
        let tmp = TempDir::new().unwrap();
        let mut id = crate::context::RuntimeContext::legacy(tmp.path())
            .unwrap()
            .identity;
        id.id = uuid::Uuid::new_v4().to_string();
        let mut board = Board::open_and_init(&id.db()).unwrap();
        let writer = Connection::open(id.db()).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let release = |conn: Connection| {
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(75));
                conn.execute_batch("COMMIT").unwrap();
            })
        };
        let handle = release(writer);
        board.bind(None, &id).unwrap();
        handle.join().unwrap();
        drop(board);

        // Rollback journal mode lets an exclusive transaction block the
        // very first schema read, before WAL configuration.
        let writer = Connection::open(id.db()).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE")
            .unwrap();
        let handle = release(writer);
        let bound = Board::open_bound(&id).unwrap();
        handle.join().unwrap();
        assert_eq!(read_identity(bound.conn()).unwrap(), Some(id));
    }

    #[test]
    fn seed_never_overwrites() {
        let (_d, mut board) = temp_board();
        assert_eq!(board.display_timezone().unwrap(), DisplayTimezone::unset());
        assert!(
            board
                .seed_setting(DISPLAY_TIMEZONE_KEY, "America/Toronto")
                .unwrap()
        );
        assert!(
            !board
                .seed_setting(DISPLAY_TIMEZONE_KEY, "Asia/Tokyo")
                .unwrap()
        );
        let row = board.get_setting(DISPLAY_TIMEZONE_KEY).unwrap().unwrap();
        assert_eq!(row.value, "America/Toronto");
        assert_eq!(row.source, "detected");
        assert_eq!(row.set_by, None);
        let dt = board.display_timezone().unwrap();
        assert_eq!(dt.tz, Tz::America__Toronto);
        assert_eq!(dt.source, ZoneSource::Detected);
    }

    #[test]
    fn set_overrides_and_records_actor() {
        let (_d, mut board) = temp_board();
        board.seed_setting(DISPLAY_TIMEZONE_KEY, "UTC").unwrap();
        board
            .set_setting(DISPLAY_TIMEZONE_KEY, "Europe/Berlin", "user")
            .unwrap();
        let row = board.get_setting(DISPLAY_TIMEZONE_KEY).unwrap().unwrap();
        assert_eq!(row.value, "Europe/Berlin");
        assert_eq!(row.source, "set");
        assert_eq!(row.set_by.as_deref(), Some("user"));
        // A later seed (next boot) leaves the explicit value alone.
        assert!(
            !board
                .seed_setting(DISPLAY_TIMEZONE_KEY, "Asia/Tokyo")
                .unwrap()
        );
        let dt = board.display_timezone().unwrap();
        assert_eq!(dt.tz, Tz::Europe__Berlin);
        assert_eq!(dt.source, ZoneSource::Set);
        assert_eq!(dt.set_by.as_deref(), Some("user"));
    }

    #[test]
    fn unparseable_stored_zone_falls_back_to_utc() {
        let (_d, mut board) = temp_board();
        board
            .set_setting(DISPLAY_TIMEZONE_KEY, "Mars/Olympus_Mons", "user")
            .unwrap();
        assert_eq!(board.display_timezone().unwrap(), DisplayTimezone::unset());
    }

    #[test]
    fn missing_table_reads_as_unset() {
        let (_d, board) = temp_board();
        board
            .conn()
            .execute("DROP TABLE board_settings", [])
            .unwrap();
        assert_eq!(board.get_setting(DISPLAY_TIMEZONE_KEY).unwrap(), None);
        assert_eq!(board.display_timezone().unwrap(), DisplayTimezone::unset());
        assert_eq!(settings_digest(board.conn()).unwrap(), 0);
    }

    fn schema_rows(board: &Board) -> Vec<(String, String, Option<String>)> {
        let mut stmt = board
            .conn()
            .prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    #[test]
    fn otherwise_current_db_without_the_table_is_migrated_additively() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("board.db");
        let before = {
            let mut board = Board::open_and_init(&path).unwrap();
            board
                .post_message("general", None, "user", "hello", &[])
                .unwrap();
            board
                .conn()
                .execute("DROP TABLE board_settings", [])
                .unwrap();
            assert!(!Board::schema_is_current(board.conn()).unwrap());
            schema_rows(&board)
        };
        let mut board = Board::open_and_init(&path).unwrap();
        assert!(Board::schema_is_current(board.conn()).unwrap());
        let after = schema_rows(&board);
        let added: Vec<_> = after
            .iter()
            .filter(|row| !before.contains(row))
            .map(|(t, n, _)| (t.as_str(), n.as_str()))
            .collect();
        assert_eq!(
            added,
            vec![
                ("index", "sqlite_autoindex_board_settings_1"),
                ("table", "board_settings"),
                ("trigger", "guard_board_settings_DELETE"),
                ("trigger", "guard_board_settings_INSERT"),
                ("trigger", "guard_board_settings_UPDATE")
            ]
        );
        assert!(before.iter().all(|row| after.contains(row)));
        assert_eq!(
            board
                .read_messages(Some("general"), None, None, 10)
                .unwrap()
                .len(),
            1
        );
        assert!(board.seed_setting(DISPLAY_TIMEZONE_KEY, "UTC").unwrap());
    }

    #[test]
    fn digest_tracks_changes() {
        let (_d, mut board) = temp_board();
        let empty = settings_digest(board.conn()).unwrap();
        assert_eq!(empty, settings_digest(board.conn()).unwrap());
        board.seed_setting(DISPLAY_TIMEZONE_KEY, "UTC").unwrap();
        let seeded = settings_digest(board.conn()).unwrap();
        assert_ne!(empty, seeded);
        assert_eq!(seeded, settings_digest(board.conn()).unwrap());
        board
            .set_setting(DISPLAY_TIMEZONE_KEY, "Asia/Kolkata", "user")
            .unwrap();
        assert_ne!(seeded, settings_digest(board.conn()).unwrap());
    }
}
