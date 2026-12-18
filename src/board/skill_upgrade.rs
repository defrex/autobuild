//! Board-side skill-upgrade notice state (ADR 017 §4.1, `docs/design/board.md`): the
//! `skill_upgrade_notices` dedupe table and its two Supervisor-guarded writes.
//!
//! Rows are namespaced by [`NoticeScope`]: shared rows keep the bare distribution fingerprint,
//! personal rows are `personal:<fingerprint>` (ADR 023, #1667). No schema change.

use anyhow::{Context, Result};
use rusqlite::params;

use super::forge::Guarded;
use super::lifecycle::supervisor_guard_tx;
use super::{Board, Message, PostOptions, now_rfc3339};

/// Director wake reason for a skill-upgrade `#intake` notice.
pub const SKILL_UPGRADE_WAKE_REASON: &str = "skill_upgrade";

/// Key prefix of personal rows in `skill_upgrade_notices`.
const PERSONAL_PREFIX: &str = "personal:";

/// Which skill tree a notice is about. It decides the dedupe key, the rows a clear or list
/// touches, and where (and whether loudly) the notice is posted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeScope {
    /// The committed `.agents/skills`: an `#intake` notice that wakes the Director to file the
    /// upgrade ticket. Keyed by the bare fingerprint (unchanged since ADR 017).
    Shared,
    /// The ignored `.autobuild/skills`: a local `#general` notice that wakes no one. Keyed by
    /// `personal:<fingerprint>`.
    Personal,
}

impl NoticeScope {
    pub fn of(kind: crate::config::LayoutKind) -> Self {
        match kind {
            crate::config::LayoutKind::Shared => Self::Shared,
            crate::config::LayoutKind::Personal => Self::Personal,
        }
    }

    /// The `skill_upgrade_notices.fingerprint` key for `fingerprint` in this scope.
    pub fn key(self, fingerprint: &str) -> String {
        match self {
            Self::Shared => fingerprint.to_string(),
            Self::Personal => format!("{PERSONAL_PREFIX}{fingerprint}"),
        }
    }

    /// The row predicate (case-sensitive `GLOB`) selecting this scope's rows.
    fn predicate(self) -> &'static str {
        match self {
            Self::Shared => "fingerprint NOT GLOB 'personal:*'",
            Self::Personal => "fingerprint GLOB 'personal:*'",
        }
    }

    /// The channel the notice goes to.
    pub fn channel(self) -> &'static str {
        match self {
            Self::Shared => "intake",
            Self::Personal => "general",
        }
    }

    fn post_options(self) -> PostOptions<'static> {
        match self {
            Self::Shared => PostOptions {
                suppress_mentions: true,
                director_wake_reason: Some(SKILL_UPGRADE_WAKE_REASON),
                ..PostOptions::default()
            },
            Self::Personal => PostOptions {
                suppress_mentions: true,
                suppress_director_wake: true,
                ..PostOptions::default()
            },
        }
    }
}

impl Board {
    /// Records `fingerprint` (as [`NoticeScope::key`]) in `skill_upgrade_notices` and, **in the
    /// same transaction**, posts `body` as `system` only if the key was new:
    ///
    /// - [`NoticeScope::Shared`]: to `#intake`, mentions suppressed, Director wake reason
    ///   `skill_upgrade`;
    /// - [`NoticeScope::Personal`]: to `#general`, mentions and the Director wake suppressed.
    ///
    /// `guard` is the Supervisor's expected lease holder; when it no longer owns the lease the
    /// transaction rolls back and nothing is written ([`Guarded::Fenced`]). `Done(None)` means the
    /// notice for this fingerprint and scope was already posted.
    pub fn post_skill_upgrade_notice_once(
        &mut self,
        guard: Option<&str>,
        scope: NoticeScope,
        fingerprint: &str,
        version: &str,
        body: &str,
    ) -> Result<Guarded<Option<Message>>> {
        let now = now_rfc3339();
        let key = scope.key(fingerprint);
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(Guarded::Fenced);
        }
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO skill_upgrade_notices (fingerprint, version, posted_at)
             VALUES (?1, ?2, ?3)",
            params![key, version, now],
        )?;
        if inserted == 0 {
            return Ok(Guarded::Done(None));
        }
        let id = Self::post_message_with_options_tx(
            &tx,
            scope.channel(),
            None,
            "system",
            body,
            &[],
            scope.post_options(),
            &now,
        )?;
        tx.execute(
            "UPDATE skill_upgrade_notices SET message_id = ?2 WHERE fingerprint = ?1",
            params![key, id],
        )?;
        let message =
            Self::get_message_tx(&tx, id)?.context("message missing immediately after insert")?;
        tx.commit()?;
        Ok(Guarded::Done(Some(message)))
    }

    /// Deletes every `skill_upgrade_notices` row of `scope` (detection found that tree's
    /// baseline current), under the same Supervisor ownership guard. Returns the number of rows
    /// removed; the other scope's rows are never touched.
    pub fn clear_skill_upgrade_notices(
        &mut self,
        guard: Option<&str>,
        scope: NoticeScope,
    ) -> Result<Guarded<usize>> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(Guarded::Fenced);
        }
        let removed = tx.execute(
            &format!(
                "DELETE FROM skill_upgrade_notices WHERE {}",
                scope.predicate()
            ),
            [],
        )?;
        tx.commit()?;
        Ok(Guarded::Done(removed))
    }

    /// `scope`'s recorded keys ([`NoticeScope::key`]), oldest first (diagnostics and tests).
    pub fn skill_upgrade_notice_fingerprints(&self, scope: NoticeScope) -> Result<Vec<String>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT fingerprint FROM skill_upgrade_notices WHERE {} ORDER BY posted_at, fingerprint",
            scope.predicate()
        ))?;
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
            .post_skill_upgrade_notice_once(
                guard,
                NoticeScope::Shared,
                fp,
                "9.9.9",
                "upgrade @lead:x @director",
            )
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
            board
                .skill_upgrade_notice_fingerprints(NoticeScope::Shared)
                .unwrap(),
            vec!["fp1".to_string(), "fp2".to_string()]
        );

        // Clearing re-arms the same fingerprint.
        assert_eq!(
            board
                .clear_skill_upgrade_notices(None, NoticeScope::Shared)
                .unwrap(),
            Guarded::Done(2)
        );
        assert!(post(&mut board, None, "fp1").done().unwrap().is_some());
        assert_eq!(intake_count(&board), 3);
    }

    #[test]
    fn personal_scope_posts_quietly_to_general_and_is_isolated() {
        let (_tmp, mut board) = board();
        let wakes_before = director_wakes(&board).len();
        let msg = board
            .post_skill_upgrade_notice_once(
                None,
                NoticeScope::Personal,
                "fp1",
                "9.9.9",
                "local @lead:x @director",
            )
            .unwrap()
            .done()
            .unwrap()
            .unwrap();
        assert_eq!(msg.channel_id, "general");
        assert_eq!(msg.author, "system");
        assert_eq!(intake_count(&board), 0);
        // No Director wake (neither channel routing nor the mention), no Lead wake.
        assert_eq!(director_wakes(&board).len(), wakes_before);
        assert!(board.list_pending_wakes(Some("lead:x")).unwrap().is_empty());
        // `message_id` lands on the scoped row, and no bare row exists.
        let rows: Vec<(String, Option<i64>)> = board
            .conn()
            .prepare(
                "SELECT fingerprint, message_id FROM skill_upgrade_notices ORDER BY fingerprint",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows, vec![("personal:fp1".to_string(), Some(msg.id))]);

        // Dedupe per scope: the same fingerprint posts once more, in the shared scope.
        assert!(matches!(
            board
                .post_skill_upgrade_notice_once(None, NoticeScope::Personal, "fp1", "9.9.9", "x")
                .unwrap(),
            Guarded::Done(None)
        ));
        assert!(post(&mut board, None, "fp1").done().unwrap().is_some());
        // A shared row that merely looks personal under a case-insensitive match stays shared.
        assert!(
            post(&mut board, None, "Personal:x")
                .done()
                .unwrap()
                .is_some()
        );
        assert_eq!(
            board
                .skill_upgrade_notice_fingerprints(NoticeScope::Shared)
                .unwrap(),
            vec!["fp1".to_string(), "Personal:x".to_string()]
        );
        assert_eq!(
            board
                .skill_upgrade_notice_fingerprints(NoticeScope::Personal)
                .unwrap(),
            vec!["personal:fp1".to_string()]
        );

        // Each clear touches only its own namespace.
        assert_eq!(
            board
                .clear_skill_upgrade_notices(None, NoticeScope::Personal)
                .unwrap(),
            Guarded::Done(1)
        );
        assert_eq!(
            board
                .skill_upgrade_notice_fingerprints(NoticeScope::Shared)
                .unwrap()
                .len(),
            2
        );
        assert!(
            board
                .post_skill_upgrade_notice_once(None, NoticeScope::Personal, "fp1", "9.9.9", "x")
                .unwrap()
                .done()
                .unwrap()
                .is_some()
        );
        assert_eq!(
            board
                .clear_skill_upgrade_notices(None, NoticeScope::Shared)
                .unwrap(),
            Guarded::Done(2)
        );
        assert_eq!(
            board
                .skill_upgrade_notice_fingerprints(NoticeScope::Personal)
                .unwrap(),
            vec!["personal:fp1".to_string()]
        );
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
                .skill_upgrade_notice_fingerprints(NoticeScope::Shared)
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
                .clear_skill_upgrade_notices(Some("sup|me"), NoticeScope::Shared)
                .unwrap()
                .is_fenced()
        );
        assert_eq!(
            board
                .skill_upgrade_notice_fingerprints(NoticeScope::Shared)
                .unwrap(),
            vec!["fp1".to_string()]
        );
        assert_eq!(
            board
                .clear_skill_upgrade_notices(Some("sup|other"), NoticeScope::Shared)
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
