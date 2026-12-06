//! Board-side skill-upgrade notice state (ADR 017 §4.1, `docs/design/board.md`): the
//! `skill_upgrade_notices` dedupe table and its two Supervisor-guarded writes.

use anyhow::{Context, Result};
use rusqlite::params;

use super::forge::Guarded;
use super::lifecycle::supervisor_guard_tx;
use super::{Board, Message, PostOptions, now_rfc3339};

/// Director wake reason for a skill-upgrade `#intake` notice.
pub const SKILL_UPGRADE_WAKE_REASON: &str = "skill_upgrade";

impl Board {
    /// Records `fingerprint` in `skill_upgrade_notices` and, **in the same transaction**, posts
    /// `body` to `#intake` as `system` (mentions suppressed, Director wake reason
    /// `skill_upgrade`) only if the fingerprint was new.
    ///
    /// `guard` is the Supervisor's expected lease holder; when it no longer owns the lease the
    /// transaction rolls back and nothing is written ([`Guarded::Fenced`]). `Done(None)` means the
    /// notice for this fingerprint was already posted.
    pub fn post_skill_upgrade_notice_once(
        &mut self,
        guard: Option<&str>,
        fingerprint: &str,
        version: &str,
        body: &str,
    ) -> Result<Guarded<Option<Message>>> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(Guarded::Fenced);
        }
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO skill_upgrade_notices (fingerprint, version, posted_at)
             VALUES (?1, ?2, ?3)",
            params![fingerprint, version, now],
        )?;
        if inserted == 0 {
            return Ok(Guarded::Done(None));
        }
        let id = Self::post_message_with_options_tx(
            &tx,
            "intake",
            None,
            "system",
            body,
            &[],
            PostOptions {
                suppress_mentions: true,
                director_wake_reason: Some(SKILL_UPGRADE_WAKE_REASON),
                ..PostOptions::default()
            },
            &now,
        )?;
        tx.execute(
            "UPDATE skill_upgrade_notices SET message_id = ?2 WHERE fingerprint = ?1",
            params![fingerprint, id],
        )?;
        let message =
            Self::get_message_tx(&tx, id)?.context("message missing immediately after insert")?;
        tx.commit()?;
        Ok(Guarded::Done(Some(message)))
    }

    /// Deletes every `skill_upgrade_notices` row (detection found the baseline current), under
    /// the same Supervisor ownership guard. Returns the number of rows removed.
    pub fn clear_skill_upgrade_notices(&mut self, guard: Option<&str>) -> Result<Guarded<usize>> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(Guarded::Fenced);
        }
        let removed = tx.execute("DELETE FROM skill_upgrade_notices", [])?;
        tx.commit()?;
        Ok(Guarded::Done(removed))
    }

    /// Fingerprints with a recorded notice, oldest first (diagnostics and tests).
    pub fn skill_upgrade_notice_fingerprints(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn().prepare(
            "SELECT fingerprint FROM skill_upgrade_notices ORDER BY posted_at, fingerprint",
        )?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::lifecycle::SUPERVISOR_LEASE;
    use tempfile::TempDir;

    fn board() -> (TempDir, Board) {
        let tmp = TempDir::new().unwrap();
        let board = Board::open_and_init(&tmp.path().join("board.db")).unwrap();
        (tmp, board)
    }

    fn set_supervisor(board: &Board, holder: &str) {
        board
            .conn()
            .execute(
                "INSERT INTO leases (resource, holder, expires_at, acquired_at)
                 VALUES (?1, ?2, '9999-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
                 ON CONFLICT(resource) DO UPDATE SET holder = excluded.holder",
                params![SUPERVISOR_LEASE, holder],
            )
            .unwrap();
    }

    fn intake_count(board: &Board) -> usize {
        board
            .read_messages(Some("intake"), None, None, 100)
            .unwrap()
            .len()
    }

    fn director_wakes(board: &Board) -> Vec<String> {
        board
            .list_pending_wakes(Some("director"))
            .unwrap()
            .into_iter()
            .map(|w| w.reason)
            .collect()
    }

    fn post(board: &mut Board, guard: Option<&str>, fp: &str) -> Guarded<Option<Message>> {
        board
            .post_skill_upgrade_notice_once(guard, fp, "9.9.9", "upgrade @lead:x @director")
            .unwrap()
    }

    #[test]
    fn posts_once_per_fingerprint_with_a_skill_upgrade_wake() {
        let (_tmp, mut board) = board();
        let msg = post(&mut board, None, "fp1").done().unwrap().unwrap();
        assert_eq!(msg.channel_id, "intake");
        assert_eq!(msg.author, "system");
        assert_eq!(intake_count(&board), 1);
        // Mentions are suppressed: only the channel-routing director wake, with our reason.
        assert_eq!(director_wakes(&board), vec!["skill_upgrade".to_string()]);
        assert!(board.list_pending_wakes(Some("lead:x")).unwrap().is_empty());
        let message_id: Option<i64> = board
            .conn()
            .query_row(
                "SELECT message_id FROM skill_upgrade_notices WHERE fingerprint = 'fp1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(message_id, Some(msg.id));

        // Same fingerprint: nothing new.
        assert!(matches!(post(&mut board, None, "fp1"), Guarded::Done(None)));
        assert_eq!(intake_count(&board), 1);
        assert_eq!(director_wakes(&board).len(), 1);

        // A new embedded set posts even while the old one is pending.
        assert!(post(&mut board, None, "fp2").done().unwrap().is_some());
        assert_eq!(intake_count(&board), 2);
        assert_eq!(
            board.skill_upgrade_notice_fingerprints().unwrap(),
            vec!["fp1".to_string(), "fp2".to_string()]
        );

        // Clearing re-arms the same fingerprint.
        assert_eq!(
            board.clear_skill_upgrade_notices(None).unwrap(),
            Guarded::Done(2)
        );
        assert!(post(&mut board, None, "fp1").done().unwrap().is_some());
        assert_eq!(intake_count(&board), 3);
    }

    #[test]
    fn writes_are_fenced_for_a_foreign_supervisor_holder() {
        let (_tmp, mut board) = board();
        set_supervisor(&board, "sup|other");
        let wakes_before = director_wakes(&board).len();
        assert!(post(&mut board, Some("sup|me"), "fp1").is_fenced());
        assert_eq!(intake_count(&board), 0);
        assert_eq!(director_wakes(&board).len(), wakes_before);
        assert!(
            board
                .skill_upgrade_notice_fingerprints()
                .unwrap()
                .is_empty()
        );

        // Owner posts, then loses the lease: clearing is fenced and keeps the row.
        set_supervisor(&board, "sup|me");
        assert!(
            post(&mut board, Some("sup|me"), "fp1")
                .done()
                .unwrap()
                .is_some()
        );
        set_supervisor(&board, "sup|other");
        assert!(
            board
                .clear_skill_upgrade_notices(Some("sup|me"))
                .unwrap()
                .is_fenced()
        );
        assert_eq!(
            board.skill_upgrade_notice_fingerprints().unwrap(),
            vec!["fp1".to_string()]
        );
        assert_eq!(
            board
                .clear_skill_upgrade_notices(Some("sup|other"))
                .unwrap(),
            Guarded::Done(1)
        );
    }

    #[test]
    fn otherwise_current_db_without_the_table_is_migrated() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("board.db");
        {
            let board = Board::open_and_init(&path).unwrap();
            board
                .conn()
                .execute("DROP TABLE skill_upgrade_notices", [])
                .unwrap();
            assert!(!Board::schema_is_current(board.conn()).unwrap());
        }
        let mut board = Board::open_and_init(&path).unwrap();
        assert!(Board::schema_is_current(board.conn()).unwrap());
        assert!(post(&mut board, None, "fp1").done().unwrap().is_some());
    }
}
