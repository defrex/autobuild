//! Chat agents and DM archiving (ADR 027).
//!
//! A chat agent is a raw harness session (`claude`, `codex`, `agy`) the user starts for one DM.
//! Its identity is `<runner>-<n>`, numbered per runner and never reused (rows are never deleted).
//! The native session it resumes each turn is derived from its latest finished `turn_runs` row,
//! so this table only records who the agent is.

use super::{Board, Channel, TurnRun, dm_channel_id, now_rfc3339, queries::row_to_turn_run};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

/// The built-in harnesses a chat can start (ADR 027 §2): `(runner, product name)`.
pub const CHAT_HARNESSES: &[(&str, &str)] = &[
    ("claude", "Claude Code"),
    ("codex", "Codex"),
    ("agy", "Antigravity"),
];

/// The product name of a chat harness runner (`claude` → `Claude Code`).
pub fn chat_harness_label(runner: &str) -> Option<&'static str> {
    CHAT_HARNESSES
        .iter()
        .find(|(r, _)| *r == runner)
        .map(|(_, l)| *l)
}

/// One chat agent row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChatAgent {
    pub peer: String,
    pub runner: String,
    /// `None` = the harness's own default model.
    pub model: Option<String>,
    pub created_at: String,
}

/// The result of [`Board::archive_dm`].
#[derive(Debug, Clone)]
pub struct ArchiveOutcome {
    pub channel: Channel,
    /// The DM was already archived (the call changed nothing but re-dropped stray wakes).
    pub already_archived: bool,
    pub wakes_dropped: usize,
    pub timers_cancelled: usize,
}

fn row_to_chat_agent(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChatAgent> {
    Ok(ChatAgent {
        peer: row.get("peer")?,
        runner: row.get("runner")?,
        model: row.get("model")?,
        created_at: row.get("created_at")?,
    })
}

/// The chat agent `peer`, read on any connection or open transaction.
pub(crate) fn chat_agent_on(conn: &Connection, peer: &str) -> Result<Option<ChatAgent>> {
    conn.query_row(
        "SELECT * FROM chat_agents WHERE peer = ?1",
        [super::instances::canonical(conn, peer)?],
        row_to_chat_agent,
    )
    .optional()
    .map_err(Into::into)
}

/// Whether `actor` is a chat agent whose DM is archived (ADR 027 §4). Shared by the dispatch
/// pre-check and the in-transaction launch refusal.
pub(crate) fn chat_is_archived_on(conn: &Connection, actor: &str) -> Result<bool> {
    let archived: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM chat_agents a JOIN channels c
             ON c.kind = 'dm' AND c.peer_instance_id = a.peer
             WHERE a.peer = ?1 AND c.archived_at IS NOT NULL)",
        [super::instances::canonical(conn, actor)?],
        |r| r.get(0),
    )?;
    Ok(archived)
}

impl Board {
    /// Creates the next chat agent for `runner` and its DM channel in one transaction
    /// (ADR 027 §2). `n` is one more than the highest ever used for the runner, bumped past any
    /// existing `dm-<runner>-<n>` channel (a legacy role that predates the reservation).
    pub fn create_chat_agent(
        &mut self,
        runner: &str,
        model: Option<&str>,
    ) -> Result<(ChatAgent, Channel)> {
        self.create_chat_at(runner, model, None)
    }
    pub fn create_chat_at(
        &mut self,
        runner: &str,
        model: Option<&str>,
        path: Option<&std::path::Path>,
    ) -> Result<(ChatAgent, Channel)> {
        if chat_harness_label(runner).is_none() {
            anyhow::bail!("unknown chat harness `{runner}`");
        }
        let model = model.map(str::trim).filter(|m| !m.is_empty());
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let max: Option<i64> = tx.query_row(
            "SELECT MAX(CAST(substr(peer, length(runner) + 2) AS INTEGER))
             FROM chat_agents WHERE runner = ?1",
            [runner],
            |r| r.get(0),
        )?;
        let mut n = max.unwrap_or(0) + 1;
        loop {
            let id = dm_channel_id(&format!("{runner}-{n}"));
            let taken: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM channels WHERE id = ?1)
                     OR EXISTS(SELECT 1 FROM chat_agents WHERE peer = ?2)",
                params![id, format!("{runner}-{n}")],
                |r| r.get(0),
            )?;
            if !taken && super::instances::lookup(&tx, &format!("{runner}-{n}"))?.is_none() {
                break;
            }
            n += 1;
        }
        let peer = format!("{runner}-{n}");
        let id = dm_channel_id(&peer);
        super::assignments::chat(&tx, &peer, path)?;
        tx.execute(
            "INSERT INTO chat_agents (peer, runner, model, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![peer, runner, model, now],
        )?;
        tx.execute(
            "INSERT INTO channels (id, kind, peer, created_at) VALUES (?1, 'dm', ?2, ?3)",
            params![id, peer, now],
        )?;
        tx.commit()?;
        let agent = self
            .chat_agent(&peer)?
            .context("chat agent missing immediately after insert")?;
        let channel = self
            .get_channel(&id)?
            .context("chat channel missing immediately after insert")?;
        Ok((agent, channel))
    }

    /// The chat agent `peer`, if one was ever created.
    pub fn chat_agent(&self, peer: &str) -> Result<Option<ChatAgent>> {
        chat_agent_on(self.conn(), peer)
    }

    /// Every chat agent, archived or not, by runner then number.
    pub fn list_chat_agents(&self) -> Result<Vec<ChatAgent>> {
        let mut stmt = self.conn().prepare(
            "SELECT * FROM chat_agents
             ORDER BY runner ASC, CAST(substr(peer, length(runner) + 2) AS INTEGER) ASC",
        )?;
        let rows = stmt.query_map([], row_to_chat_agent)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Whether `actor` is a chat agent whose DM is archived.
    pub fn chat_is_archived(&self, actor: &str) -> Result<bool> {
        chat_is_archived_on(self.conn(), actor)
    }

    /// Archives the DM with `peer` (ADR 027 §4) in one transaction and drops its pending work:
    /// for a chat agent every pending wake and timer (its archive is final), for any other peer
    /// only the pending wakes of this DM. Idempotent: an archived DM keeps its `archived_at`.
    /// A running chat-agent turn is cancelled by the supervisor's next tick, not here.
    pub fn archive_dm(&mut self, peer: &str) -> Result<ArchiveOutcome> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let key = super::instances::canonical(&tx, peer)?;
        let peer = key.as_str();
        let id: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT id, archived_at FROM channels WHERE kind = 'dm' AND coalesce(peer_instance_id,peer) = ?1",
                [peer],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((id, archived_at)) = id else {
            anyhow::bail!("no chat with `{peer}`");
        };
        let already_archived = archived_at.is_some();
        if !already_archived {
            tx.execute(
                "UPDATE channels SET archived_at = ?2 WHERE id = ?1",
                params![id, now],
            )?;
        }
        let is_chat_agent = chat_agent_on(&tx, peer)?.is_some();
        let (wakes_dropped, timers_cancelled) = if is_chat_agent {
            let wakes = tx.execute(
                "UPDATE wakes SET status = 'done', processed_at = ?2
                 WHERE coalesce(target_instance_id,target) = ?1 AND status = 'pending'",
                params![peer, now],
            )?;
            let timers = tx.execute(
                "UPDATE timers SET status = 'cancelled' WHERE coalesce(target_instance_id,target) = ?1 AND status = 'pending'",
                [peer],
            )?;
            (wakes, timers)
        } else {
            let wakes = tx.execute(
                "UPDATE wakes SET status = 'done', processed_at = ?3
                 WHERE coalesce(target_instance_id,target) = ?1 AND channel_id = ?2 AND status = 'pending'",
                params![peer, id, now],
            )?;
            (wakes, 0)
        };
        tx.commit()?;
        let channel = self
            .get_channel(&id)?
            .context("archived channel disappeared")?;
        Ok(ArchiveOutcome {
            channel,
            already_archived,
            wakes_dropped,
            timers_cancelled,
        })
    }

    /// Clears `archived_at` on the DM with `peer`. Returns whether it was archived. Callers
    /// refuse chat agents first: their archive is final (ADR 027 §4).
    pub fn unarchive_dm(&mut self, peer: &str) -> Result<bool> {
        let peer = super::instances::canonical(self.conn(), peer)?;
        let n = self.conn().execute(
            "UPDATE channels SET archived_at = NULL
             WHERE kind = 'dm' AND coalesce(peer_instance_id,peer) = ?1 AND archived_at IS NOT NULL",
            [peer],
        )?;
        Ok(n > 0)
    }

    /// Open turns of chat agents whose DM is archived: the supervisor cancels them (ADR 027 §4).
    pub fn open_turns_in_archived_chats(&self) -> Result<Vec<TurnRun>> {
        let mut stmt = self.conn().prepare(
            "SELECT t.* FROM turn_runs t
             JOIN chat_agents a ON a.peer = t.instance_id
             JOIN channels c ON c.kind = 'dm' AND c.peer_instance_id = t.instance_id
             WHERE t.ended_at IS NULL AND c.archived_at IS NOT NULL
             ORDER BY t.started_at ASC",
        )?;
        let rows = stmt.query_map([], row_to_turn_run)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Marks every pending wake for `target` done (an archived chat's stray wakes). Returns
    /// how many were dropped.
    pub fn drop_pending_wakes_for_target(&mut self, target: &str) -> Result<usize> {
        let n = self.conn().execute(
            "UPDATE wakes SET status = 'done', processed_at = ?2
             WHERE coalesce(target_instance_id,target) = ?1 AND status = 'pending'",
            params![
                super::instances::canonical(self.conn(), target)?,
                now_rfc3339()
            ],
        )?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{PostOptions, hooks};

    fn temp_board() -> (tempfile::TempDir, Board) {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        (dir, board)
    }

    fn post(board: &mut Board, channel: &str, author: &str, body: &str) -> Result<i64> {
        board
            .post_message_with_options(channel, None, author, body, &[], PostOptions::default())
            .map(|m| m.id)
    }

    fn pending_wakes(board: &Board) -> Vec<(String, Option<String>)> {
        board
            .list_pending_wakes(None)
            .unwrap()
            .into_iter()
            .map(|w| (w.target, w.channel_id))
            .collect()
    }

    #[test]
    fn numbering_is_per_runner_and_creates_the_dm() {
        let (_dir, mut board) = temp_board();
        let (a, ch) = board.create_chat_agent("claude", Some(" m ")).unwrap();
        assert_eq!(a.peer, "claude-1");
        assert_eq!(a.model.as_deref(), Some("m"));
        assert_eq!(ch.id, "dm-claude-1");
        assert_eq!(ch.kind, "dm");
        assert_eq!(ch.peer.as_deref(), Some("claude-1"));
        assert!(ch.archived_at.is_none());
        let (b, _) = board.create_chat_agent("claude", Some("  ")).unwrap();
        assert_eq!(b.peer, "claude-2");
        assert_eq!(b.model, None);
        assert_eq!(
            board.create_chat_agent("codex", None).unwrap().0.peer,
            "codex-1"
        );
        assert_eq!(
            board.create_chat_agent("agy", None).unwrap().0.peer,
            "agy-1"
        );
        assert!(board.create_chat_agent("sh:x", None).is_err());
        let peers: Vec<String> = board
            .list_chat_agents()
            .unwrap()
            .into_iter()
            .map(|a| a.peer)
            .collect();
        assert_eq!(peers, ["agy-1", "claude-1", "claude-2", "codex-1"]);
    }

    #[test]
    fn numbers_are_never_reused_and_skip_taken_channel_ids() {
        let (_dir, mut board) = temp_board();
        for _ in 0..10 {
            board.create_chat_agent("claude", None).unwrap();
        }
        board.archive_dm("claude-10").unwrap();
        // Numeric (not lexicographic) max: claude-10 > claude-9.
        assert_eq!(
            board.create_chat_agent("claude", None).unwrap().0.peer,
            "claude-11"
        );
        // A legacy role DM that predates the reservation occupies `dm-codex-1`.
        board.seed_reactive("codex-1");
        board.ensure_dm_channel("codex-1").unwrap();
        assert_eq!(
            board.create_chat_agent("codex", None).unwrap().0.peer,
            "codex-2"
        );
    }

    #[test]
    fn archive_of_a_chat_agent_drops_all_its_wakes_and_timers_and_is_idempotent() {
        let (_dir, mut board) = temp_board();
        board.create_chat_agent("claude", None).unwrap();
        post(&mut board, "dm-claude-1", "user", "hi").unwrap();
        board
            .enqueue_wake("claude-1", "timer", Some("general"), None)
            .unwrap();
        board
            .set_timer("claude-1", "dm-claude-1", "later", 600)
            .unwrap();
        board
            .enqueue_wake("director", "mention", Some("general"), None)
            .unwrap();
        board
            .conn()
            .execute_batch(
                "INSERT INTO instance_names VALUES('old-chat','claude-1');
            UPDATE channels SET peer='old-chat' WHERE peer_instance_id='claude-1';
            UPDATE timers SET target='old-chat' WHERE target_instance_id='claude-1';
            UPDATE wakes SET target='old-chat' WHERE target_instance_id='claude-1';",
            )
            .unwrap();
        let out = board.archive_dm("claude-1").unwrap();
        assert!(!out.already_archived);
        assert_eq!(out.wakes_dropped, 2);
        assert_eq!(out.timers_cancelled, 1);
        let at = out.channel.archived_at.clone().unwrap();
        assert!(board.chat_is_archived("claude-1").unwrap());
        assert_eq!(
            pending_wakes(&board),
            [("director".into(), Some("general".into()))]
        );
        let again = board.archive_dm("claude-1").unwrap();
        assert!(again.already_archived);
        assert_eq!(again.channel.archived_at.as_deref(), Some(at.as_str()));
        assert_eq!(again.wakes_dropped, 0);
        assert!(board.archive_dm("claude-9").is_err());
    }

    #[test]
    fn archive_of_a_director_chat_drops_only_that_dms_wakes_and_unarchive_restores_it() {
        let (_dir, mut board) = temp_board();
        let dm = board.ensure_dm_channel("director").unwrap();
        post(&mut board, &dm, "user", "hi").unwrap();
        board
            .enqueue_wake("director", "mention", Some("general"), None)
            .unwrap();
        let out = board.archive_dm("director").unwrap();
        assert_eq!(out.wakes_dropped, 1);
        assert_eq!(out.timers_cancelled, 0);
        assert_eq!(
            pending_wakes(&board),
            [("director".into(), Some("general".into()))]
        );
        // Not a chat agent, so the launch-time chat check never applies to it.
        assert!(!board.chat_is_archived("director").unwrap());
        assert!(board.unarchive_dm("director").unwrap());
        assert!(!board.unarchive_dm("director").unwrap());
        let ch = board.get_channel(&dm).unwrap().unwrap();
        assert!(ch.archived_at.is_none());
        assert_eq!(
            board
                .read_recent_messages(Some(&dm), None, 10)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn system_may_post_in_a_dm_and_wakes_nobody() {
        let (_dir, mut board) = temp_board();
        board.create_chat_agent("claude", None).unwrap();
        post(&mut board, "dm-claude-1", "system", "Paused: @director x").unwrap();
        post(&mut board, "dm-claude-1", "claude-1", "reply").unwrap();
        assert!(pending_wakes(&board).is_empty());
        assert!(post(&mut board, "dm-claude-1", "claude-2", "no").is_err());
        assert!(post(&mut board, "dm-claude-1", "director", "no").is_err());
        post(&mut board, "dm-claude-1", "user", "yes").unwrap();
        assert_eq!(
            pending_wakes(&board),
            [("claude-1".into(), Some("dm-claude-1".into()))]
        );
    }

    #[test]
    fn open_turns_in_archived_chats_lists_only_archived_chat_agent_turns() {
        let (_dir, mut board) = temp_board();
        board.create_chat_agent("claude", None).unwrap();
        board.create_chat_agent("claude", None).unwrap();
        board.ensure_dm_channel("director").unwrap();
        for (id, actor) in [("t1", "claude-1"), ("t2", "claude-2"), ("t3", "director")] {
            board
                .conn()
                .execute(
                    "INSERT INTO turn_runs (id, actor, runner, started_at) VALUES (?1, ?2, 'claude', ?3)",
                    params![id, actor, now_rfc3339()],
                )
                .unwrap();
        }
        board.archive_dm("claude-1").unwrap();
        board.archive_dm("director").unwrap();
        let ids: Vec<String> = board
            .open_turns_in_archived_chats()
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, ["t1"]);
    }

    #[test]
    fn post_adr_025_channels_table_gains_archived_at_and_chat_agents_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("board.db");
        {
            let mut board = Board::open_and_init(&db).unwrap();
            let dm = board.ensure_dm_channel("director").unwrap();
            post(&mut board, &dm, "user", "before").unwrap();
            board
                .conn()
                .pragma_update(None, "foreign_keys", "OFF")
                .unwrap();
            let tx = board.write_tx().unwrap();
            hooks::drop_event_triggers_tx(&tx).unwrap();
            tx.execute_batch(
                "CREATE TABLE channels_old (id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK (kind IN ('repo', 'build', 'custom', 'dm')), build_id TEXT REFERENCES builds(id) ON DELETE CASCADE, peer TEXT, pinned_summary TEXT, created_at TEXT NOT NULL);
                 INSERT INTO channels_old SELECT id, kind, build_id, peer, pinned_summary, created_at FROM channels;
                 DROP TABLE channels; ALTER TABLE channels_old RENAME TO channels;
                 DROP TABLE chat_agents;",
            )
            .unwrap();
            hooks::create_event_log_tx(&tx).unwrap();
            tx.commit().unwrap();
            board
                .conn()
                .pragma_update(None, "foreign_keys", "ON")
                .unwrap();
            assert!(!Board::schema_is_current(board.conn()).unwrap());
        }
        let mut board = Board::open_and_init(&db).unwrap();
        assert!(Board::schema_is_current(board.conn()).unwrap());
        let dm = board.get_channel("dm-director").unwrap().unwrap();
        assert_eq!(dm.peer.as_deref(), Some("director"));
        assert!(dm.archived_at.is_none());
        assert_eq!(
            board
                .read_recent_messages(Some("dm-director"), None, 10)
                .unwrap()
                .len(),
            1
        );
        for name in hooks::EVENT_TRIGGER_NAMES {
            let present: bool = board
                .conn()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND name = ?1)",
                    [name],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(present, "{name}");
        }
        assert_eq!(
            board.create_chat_agent("claude", None).unwrap().0.peer,
            "claude-1"
        );
        board.archive_dm("director").unwrap();
    }
}
