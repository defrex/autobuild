//! Durable operator-controlled loop backstops for custom reactive roles.
use super::{Board, PostOptions};
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct RoleCircuitBreaker {
    pub role: String,
    pub paused: bool,
    pub paused_at: Option<String>,
    pub reason: Option<String>,
    pub turns_in_window: i64,
    pub window_floor_at: Option<String>,
    pub resumed_by: Option<String>,
    pub resumed_at: Option<String>,
    pub updated_at: String,
}

impl Board {
    pub fn role_circuit_breaker(&self, role: &str) -> Result<Option<RoleCircuitBreaker>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT role, paused, paused_at, reason, turns_in_window, window_floor_at,
             resumed_by, resumed_at, updated_at FROM role_circuit_breakers WHERE role = ?1",
                [role],
                |r| {
                    Ok(RoleCircuitBreaker {
                        role: r.get(0)?,
                        paused: r.get(1)?,
                        paused_at: r.get(2)?,
                        reason: r.get(3)?,
                        turns_in_window: r.get(4)?,
                        window_floor_at: r.get(5)?,
                        resumed_by: r.get(6)?,
                        resumed_at: r.get(7)?,
                        updated_at: r.get(8)?,
                    })
                },
            )
            .optional()?)
    }

    /// Samples the floor only after taking the write lock, so it is ordered against launch
    /// commits: every launch committed before this resume has `started_at <= floor` and every
    /// later launch has `started_at > floor` (both sides sample inside `BEGIN IMMEDIATE`).
    pub fn resume_role(&mut self, role: &str, actor: &str) -> Result<RoleCircuitBreaker> {
        let tx = self.write_tx()?;
        resume_role_tx(&tx, role, actor, Utc::now())?;
        tx.commit()?;
        Ok(self
            .role_circuit_breaker(role)?
            .expect("resume persists state"))
    }

    #[cfg(test)]
    fn resume_role_at(
        &mut self,
        role: &str,
        actor: &str,
        now: DateTime<Utc>,
    ) -> Result<RoleCircuitBreaker> {
        let tx = self.write_tx()?;
        resume_role_tx(&tx, role, actor, now)?;
        tx.commit()?;
        Ok(self
            .role_circuit_breaker(role)?
            .expect("resume persists state"))
    }
}

fn resume_role_tx(tx: &Transaction<'_>, role: &str, actor: &str, now: DateTime<Utc>) -> Result<()> {
    let now = now.to_rfc3339();
    tx.execute(
        "INSERT INTO role_circuit_breakers
            (role, window_floor_at, resumed_by, resumed_at, updated_at)
            VALUES (?1, ?2, ?3, ?2, ?2) ON CONFLICT(role) DO UPDATE SET
            paused = 0, paused_at = NULL, reason = NULL, turns_in_window = 0,
            window_floor_at = excluded.window_floor_at, resumed_by = excluded.resumed_by,
            resumed_at = excluded.resumed_at, updated_at = excluded.updated_at",
        params![role, now, actor],
    )?;
    Ok(())
}

/// Run inside the supervisor-fenced launch transaction, before inserting the turn.
/// A false result must commit the pause but leave wakes unclaimed.
pub(crate) fn admit_role_tx(
    tx: &Transaction<'_>,
    role: &str,
    cap: u16,
    now: DateTime<Utc>,
) -> Result<bool> {
    let binding = super::instances::lookup(tx, role)?;
    let role = binding
        .as_ref()
        .filter(|i| matches!(i.kind.as_str(), "reactive" | "chat"))
        .map_or(role, |i| i.role.as_str());
    let state: Option<(bool, Option<String>)> = tx
        .query_row(
            "SELECT paused, window_floor_at FROM role_circuit_breakers WHERE role = ?1",
            [role],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if state.as_ref().is_some_and(|s| s.0) {
        return Ok(false);
    }
    if cap == 0 {
        return Ok(true);
    }
    let floor = state
        .and_then(|s| s.1)
        .map(|s| DateTime::parse_from_rfc3339(&s).map(|t| t.with_timezone(&Utc)))
        .transpose()?;
    // Parse RFC3339 rather than SQLite julianday (which rounds submillisecond values).
    // The strict resume boundary excludes pre-resume launches at identical timestamps.
    let mut statement = tx.prepare(
        "SELECT started_at FROM turn_runs t LEFT JOIN instances i ON i.id=t.instance_id WHERE
 (CASE WHEN i.kind='reactive' THEN i.role ELSE coalesce(t.instance_id,t.actor) END) = ?1
        AND (outcome_cause IS NULL OR outcome_cause NOT IN ('shutdown', 'orphaned', 'terminated', 'home-unavailable'))",
    )?;
    let mut count = 0i64;
    for started in statement.query_map([role], |r| r.get::<_, String>(0))? {
        let started = DateTime::parse_from_rfc3339(&started?)?.with_timezone(&Utc);
        if started >= now - Duration::hours(1) && floor.is_none_or(|floor| started > floor) {
            count += 1;
        }
    }
    if count < i64::from(cap) {
        return Ok(true);
    }
    let timestamp = now.to_rfc3339();
    let reason = format!("{count}/{cap} turns in the last hour");
    tx.execute(
        "INSERT INTO role_circuit_breakers
        (role, paused, paused_at, reason, turns_in_window, updated_at)
        VALUES (?1, 1, ?2, ?3, ?4, ?2) ON CONFLICT(role) DO UPDATE SET
        paused = 1, paused_at = excluded.paused_at, reason = excluded.reason,
        turns_in_window = excluded.turns_in_window, updated_at = excluded.updated_at",
        params![role, timestamp, reason, count],
    )?;
    // ADR 027 §3: a chat agent's pause is reported in its own chat (if still open), never in
    // `#escalations`, and wakes nobody.
    if super::chat_agents::chat_agent_on(tx, role)?.is_some() {
        let dm: Option<String> = tx
            .query_row(
                "SELECT id FROM channels WHERE kind = 'dm' AND peer_instance_id = ?1 AND archived_at IS NULL",
                [role],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(dm) = dm {
            Board::post_message_with_options_tx(
                tx,
                &dm,
                None,
                "system",
                &format!("Paused: {reason}. Run `ab role resume {role}` to resume."),
                &[],
                PostOptions {
                    suppress_mentions: true,
                    suppress_director_wake: true,
                    ..Default::default()
                },
                &timestamp,
            )?;
        }
        return Ok(false);
    }
    let director = super::assignments::director(tx)?;
    let prefix = if director { "@director " } else { "" };
    let message_id = Board::post_message_with_options_tx(
        tx,
        "escalations",
        None,
        "system",
        &format!(
            "{prefix}Reactive role `{role}` paused: {reason}. Run `ab role resume {role}` to resume."
        ),
        &[],
        PostOptions {
            suppress_mentions: true,
            suppress_director_wake: true,
            ..Default::default()
        },
        &timestamp,
    )?;
    if !director {
        return Ok(false);
    }
    tx.execute(
        "INSERT INTO wakes (target, reason, channel_id, message_id, status, created_at)
        SELECT intake,'channel_activity','escalations',?1,'pending',?2 FROM board_routing WHERE intake IS NOT NULL AND intake!=?3",
        params![message_id,timestamp,role],
    )?;
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at() -> DateTime<Utc> {
        "2026-12-18T12:00:00Z".parse().unwrap()
    }
    fn turn(board: &Board, id: &str, at: DateTime<Utc>, cause: Option<&str>) {
        board
            .conn()
            .execute(
                "INSERT INTO turn_runs (id, actor, runner, started_at, outcome_cause)
            VALUES (?1, 'feedback', 'test', ?2, ?3)",
                params![id, at.to_rfc3339(), cause],
            )
            .unwrap();
    }
    fn admit(board: &mut Board, cap: u16, at: DateTime<Utc>) -> bool {
        let tx = board.write_tx().unwrap();
        let allowed = admit_role_tx(&tx, "feedback", cap, at).unwrap();
        tx.commit().unwrap();
        allowed
    }
    fn board() -> (tempfile::TempDir, Board) {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        (dir, board)
    }

    #[test]
    fn pause_is_durable_emits_one_director_wake_and_retains_pending_work() {
        let (dir, mut board) = board();
        board.seed_reactive("feedback");
        board
            .enqueue_wake("feedback", "mention", None, None)
            .unwrap();
        turn(&board, "one", at(), None);
        assert!(!admit(&mut board, 1, at()));
        assert!(!admit(&mut board, 1, at()));
        assert!(!admit(&mut board, 0, at()));
        assert_eq!(board.list_pending_wakes(Some("director")).unwrap().len(), 1);
        assert_eq!(board.list_pending_wakes(Some("feedback")).unwrap().len(), 1);
        drop(board);
        let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        assert!(!admit(&mut board, 100, at()));
        let resumed = board.resume_role_at("feedback", "user", at()).unwrap();
        assert!(!resumed.paused);
        assert_eq!(resumed.resumed_by.as_deref(), Some("user"));
        assert!(resumed.paused_at.is_none());
        assert!(resumed.reason.is_none());
        // A pre-resume launch at precisely the same timestamp must not re-trip cap=1.
        assert!(admit(&mut board, 1, at()));
        turn(&board, "after", at() + Duration::nanoseconds(1), None);
        assert!(!admit(&mut board, 1, at() + Duration::seconds(1)));
    }

    #[test]
    fn resume_samples_its_floor_after_taking_the_write_lock() {
        let (dir, mut board) = board();
        let mut other = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        // A launch holds the write lock; a concurrent resume blocks on `BEGIN IMMEDIATE`.
        let tx = board.write_tx().unwrap();
        let resumer = std::thread::spawn(move || other.resume_role("feedback", "user").unwrap());
        std::thread::sleep(std::time::Duration::from_millis(100));
        let launched = Utc::now();
        tx.execute(
            "INSERT INTO turn_runs (id, actor, runner, started_at) VALUES ('pre', 'feedback', 'test', ?1)",
            [launched.to_rfc3339()],
        )
        .unwrap();
        tx.commit().unwrap();
        let resumed = resumer.join().unwrap();
        let floor: DateTime<Utc> = resumed.window_floor_at.unwrap().parse().unwrap();
        assert!(
            floor >= launched,
            "floor {floor} precedes committed launch {launched}"
        );
        // The pre-resume launch is excluded, so cap=1 admits the next turn.
        assert!(admit(&mut board, 1, Utc::now()));
    }

    #[test]
    fn rolling_boundary_includes_null_and_failures_excludes_operator_interruptions() {
        let (_dir, mut board) = board();
        turn(
            &board,
            "old",
            at() - Duration::hours(1) - Duration::seconds(1),
            None,
        );
        turn(&board, "shutdown", at(), Some("shutdown"));
        turn(&board, "orphaned", at(), Some("orphaned"));
        turn(&board, "terminated", at(), Some("terminated"));
        turn(&board, "drift", at(), Some("home-unavailable"));
        assert!(admit(&mut board, 1, at()));
        turn(&board, "boundary", at() - Duration::hours(1), None);
        assert!(admit(&mut board, 2, at()));
        turn(
            &board,
            "failed",
            at(),
            Some(crate::board::lifecycle::OutcomeCause::AssumedDead.as_str()),
        );
        assert!(!admit(&mut board, 2, at()));
        assert_eq!(
            board
                .role_circuit_breaker("feedback")
                .unwrap()
                .unwrap()
                .turns_in_window,
            2
        );
    }

    #[test]
    fn additive_migration_recreates_missing_breaker_without_losing_messages() {
        let (dir, board) = board();
        board
            .conn()
            .execute("DROP TABLE role_circuit_breakers", [])
            .unwrap();
        let before: i64 = board
            .conn()
            .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        drop(board);
        for _ in 0..2 {
            let board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
            assert!(board.role_circuit_breaker("feedback").unwrap().is_none());
            let after: i64 = board
                .conn()
                .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
                .unwrap();
            assert_eq!(before, after);
        }
    }

    fn chat_pause(archived: bool) -> (tempfile::TempDir, Board) {
        let (dir, mut board) = board();
        board.create_chat_agent("claude", None).unwrap();
        board
            .post_message("dm-claude-1", None, "user", "hi", &[])
            .unwrap();
        if archived {
            board.archive_dm("claude-1").unwrap();
        }
        board
            .conn()
            .execute(
                "INSERT INTO turn_runs (id, actor, runner, started_at) VALUES ('one', 'claude-1', 'claude', ?1)",
                [at().to_rfc3339()],
            )
            .unwrap();
        for _ in 0..2 {
            let tx = board.write_tx().unwrap();
            assert!(!admit_role_tx(&tx, "claude-1", 1, at()).unwrap());
            tx.commit().unwrap();
        }
        (dir, board)
    }

    fn count(board: &Board, channel: &str, author: &str) -> i64 {
        board
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE channel_id = ?1 AND author = ?2",
                [channel, author],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn chat_agent_pause_posts_one_notice_in_its_dm_and_wakes_nobody() {
        let (_dir, mut board) = chat_pause(false);
        board.create_chat_agent("claude", None).unwrap();
        let tx = board.write_tx().unwrap();
        assert!(admit_role_tx(&tx, "claude-2", 1, at()).unwrap());
        tx.commit().unwrap();
        assert_eq!(count(&board, "dm-claude-2", "system"), 0);
        assert_eq!(count(&board, "dm-claude-1", "system"), 1);
        let body: String = board
            .conn()
            .query_row(
                "SELECT body FROM messages WHERE channel_id = 'dm-claude-1' AND author = 'system'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            body,
            "Paused: 1/1 turns in the last hour. Run `ab role resume claude-1` to resume."
        );
        assert_eq!(count(&board, "escalations", "system"), 0);
        assert!(
            board
                .list_pending_wakes(Some("director"))
                .unwrap()
                .is_empty()
        );
        // The user's wake is kept for after `ab role resume`.
        assert_eq!(board.list_pending_wakes(Some("claude-1")).unwrap().len(), 1);
        assert!(
            board
                .role_circuit_breaker("claude-1")
                .unwrap()
                .unwrap()
                .paused
        );
        assert!(!board.resume_role("claude-1", "user").unwrap().paused);
        assert!(board.role_circuit_breaker("claude-2").unwrap().is_none());
    }

    #[test]
    fn archived_chat_agent_pause_posts_nothing() {
        let (_dir, board) = chat_pause(true);
        assert_eq!(count(&board, "dm-claude-1", "system"), 0);
        assert_eq!(count(&board, "escalations", "system"), 0);
        assert!(
            board
                .list_pending_wakes(Some("director"))
                .unwrap()
                .is_empty()
        );
    }
}
