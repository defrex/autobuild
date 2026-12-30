#![allow(clippy::type_complexity)]

use std::path::Path;

use rusqlite::Connection;
use tempfile::TempDir;

use super::*;
use crate::board::tickets_table_ddl;

const LEGACY_SCHEMA: &str = include_str!("legacy_schema_pre_t41.sql");

fn temp_board() -> (TempDir, Board) {
    let dir = TempDir::new().expect("tempdir");
    let db = dir.path().join("board.db");
    let board = Board::open_and_init(&db).expect("open_and_init");
    (dir, board)
}

fn ctx(runner: &str, model: Option<&str>) -> ResumeContext {
    ResumeContext {
        runner: runner.to_string(),
        model: model.map(str::to_string),
        adapter_supports_resume: true,
        workdir_exists: true,
        resume_interrupted: true,
        max_resume_chain: 3,
    }
}

/// Creates a legacy (pre-T-41) Board populated with jobs in every legacy status.
fn legacy_db(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.pragma_update(None, "foreign_keys", "ON").unwrap();
    conn.execute_batch(&tickets_table_ddl("tickets", true))
        .unwrap();
    conn.execute_batch(LEGACY_SCHEMA).unwrap();
    let now = now_rfc3339();
    conn.execute(
        "INSERT INTO builds (id, slug, target_branch, branch, worktree_path, status, stage, turns_budget, created_at, updated_at)
         VALUES ('bld_legacy', 'legacy', 'main', 'ab/legacy', '/tmp/legacy', 'active', 'coding', 10, ?1, ?1)",
        params![now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO channels (id, kind, build_id, created_at) VALUES ('build-legacy', 'build', 'bld_legacy', ?1)",
        params![now],
    )
    .unwrap();
    for (i, status) in ["queued", "running", "completed", "failed", "cancelled"]
        .iter()
        .enumerate()
    {
        conn.execute(
            "INSERT INTO specialist_jobs (id, build_id, role, prompt, write_access, status, created_at)
             VALUES (?1, 'bld_legacy', 'coder', 'p', 1, ?2, ?3)",
            params![format!("job_legacy_{i}"), status, now],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, ended_at, exit_code)
         VALUES ('trn_legacy', 'lead:legacy', 'bld_legacy', 'claude', ?1, ?1, 0)",
        params![now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO wakes (target, reason, status, created_at) VALUES ('lead:legacy', 'timer', 'running', ?1)",
        params![now],
    )
    .unwrap();
}

#[test]
fn migrates_legacy_db_preserving_rows_and_adding_lineage() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("board.db");
    legacy_db(&db);
    let board =
        Board::open_with_checkouts(&db, false, &[crate::board::changes::fixture()]).unwrap();
    let jobs = board.list_specialist_jobs(None, None).unwrap();
    assert_eq!(jobs.len(), 5, "every legacy row survives");
    assert!(jobs.iter().all(|j| j.retry_of_job_id.is_none()
        && j.retry_mode.is_none()
        && j.resume_of_job_id.is_none()
        && j.turn_id.is_none()
        && !j.assignment_updated));
    let statuses: BTreeSet<String> = jobs.iter().map(|j| j.status.clone()).collect();
    assert_eq!(statuses.len(), 5);
    // The CHECK now accepts `interrupted`.
    board
        .conn()
        .execute(
            "UPDATE specialist_jobs SET status = 'interrupted' WHERE id = 'job_legacy_1'",
            [],
        )
        .unwrap();
    // Legacy turn and wake columns are NULL.
    let t = board.get_turn_run("trn_legacy").unwrap().unwrap();
    assert!(t.outcome.is_none() && t.runner_session_id.is_none());
    let w: Option<String> = board
        .conn()
        .query_row("SELECT claimed_by_turn_id FROM wakes LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(w.is_none());
    // All post-migration indexes exist and the schema is current.
    for (name, _) in crate::board::POST_MIGRATION_INDEXES {
        let present: bool = board
            .conn()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1)",
                [name],
                |r| r.get(0),
            )
            .unwrap();
        assert!(present, "missing index {name}");
    }
    assert!(Board::schema_is_current(board.conn()).unwrap());
    let fk: Vec<String> = board
        .conn()
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert!(fk.is_empty(), "foreign_key_check: {fk:?}");
    let fk_on: i64 = board
        .conn()
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .unwrap();
    assert_eq!(fk_on, 1);
    // The self-reference targets `specialist_jobs`, never a temporary name.
    let ddl: String = board
        .conn()
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'specialist_jobs'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!ddl.contains("specialist_jobs_new"));
    assert!(ddl.contains("REFERENCES specialist_jobs(id)"));
}

#[test]
fn migration_is_idempotent_and_keeps_self_linked_rows() {
    let (dir, mut board) = temp_board();
    let b = board
        .create_build("alpha", None, "main", "ab/alpha", "/tmp/alpha", None, 10)
        .unwrap();
    let j1 = board
        .enqueue_specialist_job(&b.id, "coder", Some(1), "do it", true, false)
        .ok();
    // thread_id 1 may not exist; fall back to no thread.
    let j1 = match j1 {
        Some(j) => j,
        None => board
            .enqueue_specialist_job(&b.id, "coder", None, "do it", true, false)
            .unwrap(),
    };
    board
        .conn()
        .execute(
            "UPDATE specialist_jobs SET status = 'interrupted' WHERE id = ?1",
            [&j1.id],
        )
        .unwrap();
    // A populated per-spawn request (runner + model + args) must survive every rebuild (R8).
    let request = crate::runner_overrides::PartialRunnerOverride {
        runner: Some("cmd:/bin/true".to_string()),
        model: Some("m2".to_string()),
        args: Some(vec!["--x".to_string(), "--y z".to_string()]),
    };
    let j2 = board
        .enqueue_specialist_job_with_lineage(
            &b.id,
            "coder",
            None,
            "do it",
            true,
            false,
            Some((&j1.id, RetryMode::Resume)),
            false,
            Some(&request),
        )
        .unwrap();
    assert_eq!(j2.spawn_override.as_ref(), Some(&request));
    let path = dir.path().join("board.db");
    drop(board);
    for _ in 0..2 {
        let reopened =
            Board::open_with_checkouts(&path, false, &[crate::board::changes::fixture()]).unwrap();
        let again = reopened.get_specialist_job(&j2.id).unwrap().unwrap();
        assert_eq!(again.retry_of_job_id.as_deref(), Some(j1.id.as_str()));
        assert_eq!(again.resume_of_job_id.as_deref(), Some(j1.id.as_str()));
        assert_eq!(again.retry_mode.as_deref(), Some("resume"));
        assert_eq!(again.spawn_override.as_ref(), Some(&request));
    }
    // Forcing a rebuild on an already-upgraded DB keeps the self-linked rows.
    let mut b2 = Board::open(&path).unwrap();
    b2.conn()
        .pragma_update(None, "foreign_keys", "OFF")
        .unwrap();
    {
        let tx = b2.write_tx().unwrap();
        Board::rebuild_specialist_jobs_table_tx(&tx).unwrap();
        tx.commit().unwrap();
    }
    b2.conn().pragma_update(None, "foreign_keys", "ON").unwrap();
    let again = b2.get_specialist_job(&j2.id).unwrap().unwrap();
    assert_eq!(again.retry_of_job_id.as_deref(), Some(j1.id.as_str()));
    assert_eq!(again.resume_of_job_id.as_deref(), Some(j1.id.as_str()));
    assert_eq!(again.retry_mode.as_deref(), Some("resume"));
    assert_eq!(again.spawn_override.as_ref(), Some(&request));
    // The un-requested parent stays NULL rather than picking up a stray value.
    let parent = b2.get_specialist_job(&j1.id).unwrap().unwrap();
    assert_eq!(parent.spawn_override, None);
    drop(b2);
    // And after a reopen through the migrating path.
    let reopened =
        Board::open_with_checkouts(&path, false, &[crate::board::changes::fixture()]).unwrap();
    let again = reopened.get_specialist_job(&j2.id).unwrap().unwrap();
    assert_eq!(again.spawn_override.as_ref(), Some(&request));
    assert_eq!(again.retry_of_job_id.as_deref(), Some(j1.id.as_str()));
}

#[test]
fn migration_failure_rolls_back_and_restores_foreign_keys() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("board.db");
    legacy_db(&db);
    {
        // A dangling build reference makes the rebuild's foreign_key_check fail.
        let conn = Connection::open(&db).unwrap();
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        conn.execute(
            "INSERT INTO specialist_jobs (id, build_id, role, prompt, write_access, status, created_at)
             VALUES ('job_dangling', 'bld_missing', 'coder', 'p', 1, 'queued', 'x')",
            [],
        )
        .unwrap();
    }
    let err =
        Board::open_with_checkouts(&db, false, &[crate::board::changes::fixture()]).unwrap_err();
    assert!(format!("{err:#}").contains("foreign_key_check"), "{err:#}");
    let board = Board::open(&db).unwrap();
    let fk_on: i64 = board
        .conn()
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .unwrap();
    assert_eq!(fk_on, 1);
    let ddl: String = board
        .conn()
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'specialist_jobs'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        !ddl.contains("'interrupted'"),
        "legacy table must be untouched"
    );
    let n: i64 = board
        .conn()
        .query_row("SELECT COUNT(*) FROM specialist_jobs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 6);
}

/// §N′.1: the NULL-safe lineage CHECK accept/reject matrix, on a fresh and a migrated DB.
#[test]
fn lineage_check_matrix_is_null_safe() {
    fn run(board: &Board, build_id: &str) {
        let conn = board.conn();
        let now = now_rfc3339();
        conn.execute(
            "INSERT INTO specialist_jobs (id, build_id, role, prompt, write_access, status, created_at)
             VALUES ('job_parent', ?1, 'coder', 'p', 1, 'interrupted', ?2)",
            params![build_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO specialist_jobs (id, build_id, role, prompt, write_access, status, created_at)
             VALUES ('job_other', ?1, 'coder', 'p', 1, 'completed', ?2)",
            params![build_id, now],
        )
        .unwrap();
        let insert = |id: &str,
                      retry_of: Option<&str>,
                      mode: Option<&str>,
                      resume_of: Option<&str>|
         -> rusqlite::Result<usize> {
            conn.execute(
                "INSERT INTO specialist_jobs (id, build_id, role, prompt, write_access, status, created_at,
                                              retry_of_job_id, retry_mode, resume_of_job_id)
                 VALUES (?1, ?2, 'coder', 'p', 1, 'queued', ?3, ?4, ?5, ?6)",
                params![id, build_id, now, retry_of, mode, resume_of],
            )
        };
        let rejected: &[(&str, Option<&str>, Option<&str>, Option<&str>)] = &[
            ("r1", Some("job_parent"), None, Some("job_parent")), // resume_of with mode NULL
            ("r2", None, Some("resume"), Some("job_parent")),     // resume_of with retry_of NULL
            ("r3", Some("job_parent"), Some("resume"), None),     // resume with resume_of NULL
            ("r4", None, Some("resume"), None),                   // resume with retry_of NULL
            ("r5", Some("job_parent"), Some("resume"), Some("job_other")), // mismatch
            (
                "r6",
                Some("job_parent"),
                Some("fresh_retry"),
                Some("job_parent"),
            ),
            ("r7", None, Some("fresh_retry"), None), // mode without retry_of
            ("r8", Some("job_parent"), None, None),  // retry_of without mode
            ("r9", Some("job_parent"), Some("bogus"), None),
        ];
        for (id, retry_of, mode, resume_of) in rejected {
            assert!(
                insert(id, *retry_of, *mode, *resume_of).is_err(),
                "expected CHECK rejection for {id}"
            );
        }
        insert("a1", Some("job_parent"), Some("resume"), Some("job_parent")).unwrap();
        conn.execute("DELETE FROM specialist_jobs WHERE id = 'a1'", [])
            .unwrap();
        insert("a2", Some("job_parent"), Some("fresh_retry"), None).unwrap();
        conn.execute("DELETE FROM specialist_jobs WHERE id = 'a2'", [])
            .unwrap();
        insert("a3", Some("job_parent"), Some("fresh_continuation"), None).unwrap();
        insert("a4", None, None, None).unwrap();
        // At most one successor per job.
        assert!(insert("a5", Some("job_parent"), Some("fresh_retry"), None).is_err());
    }

    let (_dir, mut board) = temp_board();
    let b = board
        .create_build("alpha", None, "main", "ab/alpha", "/tmp/alpha", None, 10)
        .unwrap();
    run(&board, &b.id);

    let dir = TempDir::new().unwrap();
    let db = dir.path().join("board.db");
    legacy_db(&db);
    let migrated =
        Board::open_with_checkouts(&db, false, &[crate::board::changes::fixture()]).unwrap();
    run(&migrated, "bld_legacy");
}

#[test]
fn lease_semantics_for_supervisor_and_orphan_holds() {
    let (_dir, mut board) = temp_board();
    assert!(board.acquire_lease(SUPERVISOR_LEASE, "x", 30).is_err());
    assert!(board.release_lease(SUPERVISOR_LEASE, None).is_err());

    // An expired orphan hold is never reaped by acquisition and is always reported active.
    board
        .conn()
        .execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at)
             VALUES ('worktree-write:x', 'orphan-hold:trn_a', '2000-01-01T00:00:00+00:00', '2000-01-01T00:00:00+00:00')",
            [],
        )
        .unwrap();
    assert!(
        !board
            .acquire_lease("worktree-write:x", "job_1", 60)
            .unwrap()
    );
    let active = board.get_active_lease("worktree-write:x").unwrap().unwrap();
    assert_eq!(active.holder, "orphan-hold:trn_a");
    board.release_lease("worktree-write:x", None).unwrap();
    assert!(
        board
            .get_active_lease("worktree-write:x")
            .unwrap()
            .is_some()
    );
    {
        let tx = board.write_tx().unwrap();
        assert_eq!(release_orphan_holds_tx(&tx, "trn_other").unwrap(), 0);
        assert_eq!(release_orphan_holds_tx(&tx, "trn_a").unwrap(), 1);
        tx.commit().unwrap();
    }
    assert!(
        board
            .acquire_lease("worktree-write:x", "job_1", 60)
            .unwrap()
    );
}

#[test]
fn supervisor_takeover_is_exact_holder_and_renewal_detects_loss() {
    let (_dir, mut board) = temp_board();
    assert_eq!(
        board.take_over_supervisor_lease(None, "sup|a", 30).unwrap(),
        TakeOver::Acquired
    );
    // A contender that observed the empty slot loses the race.
    assert_eq!(
        board.take_over_supervisor_lease(None, "sup|b", 30).unwrap(),
        TakeOver::Raced {
            current: Some("sup|a".into())
        }
    );
    // Two contenders observing the same dead holder: exactly one wins.
    assert_eq!(
        board
            .take_over_supervisor_lease(Some("sup|a"), "sup|b", 30)
            .unwrap(),
        TakeOver::Acquired
    );
    assert!(matches!(
        board
            .take_over_supervisor_lease(Some("sup|a"), "sup|c", 30)
            .unwrap(),
        TakeOver::Raced { .. }
    ));
    assert!(board.renew_supervisor_lease("sup|b", 30).unwrap());
    assert!(!board.renew_supervisor_lease("sup|a", 30).unwrap());
    assert!(board.take_over_supervisor_lease(None, "x", 0).is_err());
    assert!(
        board
            .take_over_supervisor_lease(Some("sup|b"), "x", i64::MAX)
            .is_err()
    );
    assert!(board.release_supervisor_lease("sup|b").unwrap());
    assert!(board.observe_supervisor_lease().unwrap().is_none());
}

fn insert_turn(board: &Board, id: &str, resumed_from: Option<&str>) {
    board
        .conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, runner, started_at, ended_at, outcome, runner_session_id, resumed_from_turn_id)
             VALUES (?1, 'lead:x', 'claude', ?2, ?2, 'interrupted', 'sess', ?3)",
            params![id, now_rfc3339(), resumed_from],
        )
        .unwrap();
}

#[test]
fn resume_chain_depth_is_bounded_and_detects_broken_links() {
    let (_dir, board) = temp_board();
    insert_turn(&board, "t0", None);
    insert_turn(&board, "t1", Some("t0"));
    insert_turn(&board, "t2", Some("t1"));
    insert_turn(&board, "t3", Some("t2"));
    assert_eq!(board.resume_chain_depth("t0", 3).unwrap(), Some(0));
    assert_eq!(board.resume_chain_depth("t2", 3).unwrap(), Some(2));
    assert_eq!(board.resume_chain_depth("t3", 3).unwrap(), Some(3));
    assert_eq!(board.resume_chain_depth("t3", 2).unwrap(), Some(2));
    assert_eq!(board.resume_chain_depth("t3", 0).unwrap(), Some(0));
    assert_eq!(board.resume_chain_depth("t3", 64).unwrap(), Some(3));
    assert_eq!(board.resume_chain_depth("missing", 3).unwrap(), None);
    board
        .conn()
        .execute("PRAGMA foreign_keys = OFF", [])
        .unwrap();
    insert_turn(&board, "tb", Some("gone"));
    assert_eq!(board.resume_chain_depth("tb", 3).unwrap(), None);
    assert_eq!(board.resume_chain_depth("tb", 1).unwrap(), None);
    // A cap of zero is reached immediately (never resumable).
    assert_eq!(board.resume_chain_depth("tb", 0).unwrap(), Some(0));
}

#[test]
fn eligibility_table() {
    let base = TurnRun {
        id: "t".into(),
        actor: "coder:x".into(),
        runner: "claude".into(),
        model: Some("m".into()),
        outcome: Some("interrupted".into()),
        runner_session_id: Some("s".into()),
        ..Default::default()
    };
    let c = ctx("claude", Some("m"));
    assert_eq!(eligible(&base, Some(0), &c), Ok(()));
    let timed = TurnRun {
        outcome: Some("timed_out".into()),
        ..base.clone()
    };
    assert_eq!(eligible(&timed, Some(2), &c), Ok(()));
    for bad in [None, Some("succeeded"), Some("failed")] {
        let t = TurnRun {
            outcome: bad.map(str::to_string),
            ..base.clone()
        };
        assert!(matches!(
            eligible(&t, Some(0), &c),
            Err(Ineligible::Outcome(_))
        ));
    }
    let ad = TurnRun {
        outcome_cause: Some("assumed-dead".into()),
        ..base.clone()
    };
    assert_eq!(eligible(&ad, Some(0), &c), Err(Ineligible::AssumedDead));
    let terminated = TurnRun {
        outcome_cause: Some("terminated".into()),
        ..base.clone()
    };
    assert_eq!(
        eligible(&terminated, Some(0), &c),
        Err(Ineligible::Terminated)
    );
    for sid in [None, Some("  ")] {
        let t = TurnRun {
            runner_session_id: sid.map(str::to_string),
            ..base.clone()
        };
        assert_eq!(eligible(&t, Some(0), &c), Err(Ineligible::NoSession));
    }
    let unsupported = ResumeContext {
        adapter_supports_resume: false,
        ..c.clone()
    };
    assert_eq!(
        eligible(&base, Some(0), &unsupported),
        Err(Ineligible::AdapterUnsupported)
    );
    assert!(matches!(
        eligible(&base, Some(0), &ctx("codex", Some("m"))),
        Err(Ineligible::RunnerChanged { .. })
    ));
    assert!(matches!(
        eligible(&base, Some(0), &ctx("claude", Some("other"))),
        Err(Ineligible::ModelChanged { .. })
    ));
    assert!(matches!(
        eligible(&base, Some(0), &ctx("claude", None)),
        Err(Ineligible::ModelChanged { .. })
    ));
    let nodir = ResumeContext {
        workdir_exists: false,
        ..c.clone()
    };
    assert_eq!(
        eligible(&base, Some(0), &nodir),
        Err(Ineligible::WorkdirMissing)
    );
    assert_eq!(
        eligible(&base, Some(3), &c),
        Err(Ineligible::ChainCap { cap: 3 })
    );
    assert_eq!(eligible(&base, None, &c), Err(Ineligible::BrokenChain));
    let zero = ResumeContext {
        max_resume_chain: 0,
        ..c.clone()
    };
    assert_eq!(
        eligible(&base, Some(0), &zero),
        Err(Ineligible::ChainCap { cap: 0 })
    );
    let disabled = ResumeContext {
        resume_interrupted: false,
        ..c
    };
    assert_eq!(
        eligible(&base, Some(0), &disabled),
        Err(Ineligible::Disabled)
    );
}

struct Fixture {
    _dir: TempDir,
    board: Board,
    build_id: String,
}

fn fixture() -> Fixture {
    let (dir, mut board) = temp_board();
    board.seed_reactive("feedback");
    let b = board
        .create_build("alpha", None, "main", "ab/alpha", "/tmp/alpha", None, 10)
        .unwrap();
    board
        .take_over_supervisor_lease(None, "sup|me", 30)
        .unwrap();
    Fixture {
        _dir: dir,
        board,
        build_id: b.id,
    }
}

const GUARD: Option<&str> = Some("sup|me");

fn launch_job(f: &mut Fixture, job: &SpecialistJob, turn_id: &str, resumed_from: Option<&str>) {
    let delivery = PromptDelivery {
        launch_hwm: Some(f.board.latest_message_id("alpha").unwrap()),
        ..PromptDelivery::new()
    };
    let spec = LaunchSpec {
        capture: None,
        review_turns_interval: 0,
        turn_id,
        actor: "coder:alpha",
        build_id: Some(&f.build_id),
        runner: "claude",
        model: None,
        transcript_path: "runs/x.log",
        supervisor_holder: GUARD,
        lease_holder: None,
        resumed_from_turn_id: resumed_from,
        runner_session_id: Some(&format!("sess-{turn_id}")),
        session_source: Some(SessionSource::Preassigned),
        prompt_delivery: Some(&delivery),
        claimed_wake_ids: &[],
        specialist: Some(SpecialistLaunch {
            job_id: &job.id,
            write_lease: Some(("worktree-write:alpha", 120)),
        }),
        resume: None,
    };
    f.board.launch_turn(&spec).unwrap().unwrap();
}

fn complete(
    f: &mut Fixture,
    turn_id: &str,
    outcome: TurnOutcome,
    cause: Option<OutcomeCause>,
) -> CompletionResult {
    complete_after(f, turn_id, outcome, cause, 1000)
}

fn complete_after(
    f: &mut Fixture,
    turn_id: &str,
    outcome: TurnOutcome,
    cause: Option<OutcomeCause>,
    duration_ms: i64,
) -> CompletionResult {
    f.board
        .complete_turn(&CompletionInput {
            coordinator_failure: None,
            turn_id: turn_id.into(),
            classified: Classified::new(outcome, cause, Some(0)),
            duration_ms,
            transcript_path: None,
            usage: None,
            tail_excerpt: String::new(),
            primary_tail_excerpt: String::new(),
            error: None,
            supervisor_holder: GUARD.map(str::to_string),
            resume_ctx: Some(ctx("claude", None)),
            note: None,
        })
        .unwrap()
}

/// The specialist timeout notice reports the turn's real (truncated) run time, not a
/// minute count clamped to `1m`.
#[test]
fn timeout_notice_reports_the_real_duration() {
    for (turn, duration_ms, want) in [("t1", 3_000, "3s"), ("t2", 1_830_000, "30m30s")] {
        let mut f = fixture();
        let job = f
            .board
            .enqueue_specialist_job(&f.build_id, "coder", None, "work", true, false)
            .unwrap();
        launch_job(&mut f, &job, turn, None);
        let CompletionResult::Completed(_) =
            complete_after(&mut f, turn, TurnOutcome::TimedOut, None, duration_ms)
        else {
            panic!()
        };
        let body: String = f
            .board
            .conn()
            .query_row(
                "SELECT body FROM messages WHERE channel_id = 'alpha' AND body LIKE '%TIMED OUT%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            body.contains(&format!("TIMED OUT after {want} — ")),
            "{body}"
        );
        assert!(!body.contains("after 1m"), "{body}");
    }
}

fn specialist_done_count(board: &Board) -> i64 {
    board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE reason = 'specialist_done'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn specialist_outcome_table() {
    // (outcome, cause, resumed, expected job status, successor mode, specialist_done)
    let rows: &[(
        TurnOutcome,
        Option<OutcomeCause>,
        bool,
        &str,
        Option<&str>,
        bool,
    )] = &[
        (TurnOutcome::Succeeded, None, false, "completed", None, true),
        (TurnOutcome::Failed, None, false, "failed", None, true),
        (
            TurnOutcome::TimedOut,
            Some(OutcomeCause::Timeout),
            false,
            "interrupted",
            None,
            true,
        ),
        (
            TurnOutcome::TimedOut,
            Some(OutcomeCause::Timeout),
            true,
            "interrupted",
            None,
            true,
        ),
        (
            TurnOutcome::Interrupted,
            Some(OutcomeCause::Shutdown),
            false,
            "interrupted",
            Some("resume"),
            false,
        ),
        (
            TurnOutcome::Interrupted,
            Some(OutcomeCause::Orphaned),
            true,
            "interrupted",
            Some("resume"),
            false,
        ),
        (
            TurnOutcome::Interrupted,
            Some(OutcomeCause::AssumedDead),
            false,
            "interrupted",
            None,
            true,
        ),
        (
            TurnOutcome::Failed,
            None,
            true,
            "failed",
            Some("fresh_retry"),
            false,
        ),
    ];
    for (outcome, cause, resumed, status, mode, done) in rows {
        let mut f = fixture();
        let job = f
            .board
            .enqueue_specialist_job(&f.build_id, "coder", None, "assignment", true, false)
            .unwrap();
        if *resumed {
            insert_turn(&f.board, "t_prev", None);
            f.board.conn().execute("UPDATE turn_runs SET actor='coder:alpha',build_id=?1,instance_id=(SELECT instance_id FROM specialist_jobs WHERE id=?2) WHERE id='t_prev'",params![f.build_id,job.id]).unwrap();
        }
        launch_job(&mut f, &job, "t_now", resumed.then_some("t_prev"));
        assert!(
            f.board
                .get_active_lease("worktree-write:alpha")
                .unwrap()
                .is_some()
        );
        let res = complete(&mut f, "t_now", *outcome, *cause);
        let CompletionResult::Completed(summary) = res else {
            panic!("expected completion, got {res:?}");
        };
        let job_after = f.board.get_specialist_job(&job.id).unwrap().unwrap();
        assert_eq!(
            job_after.status, *status,
            "row {outcome:?}/{cause:?}/{resumed}"
        );
        assert_eq!(
            summary.successor_mode, *mode,
            "row {outcome:?}/{cause:?}/{resumed}"
        );
        assert_eq!(specialist_done_count(&f.board), *done as i64);
        assert!(
            f.board
                .get_active_lease("worktree-write:alpha")
                .unwrap()
                .is_none()
        );
        if let Some(succ) = &summary.successor_job_id {
            let s = f.board.get_specialist_job(succ).unwrap().unwrap();
            assert_eq!(s.prompt, "assignment");
            assert_eq!(s.retry_of_job_id.as_deref(), Some(job.id.as_str()));
            assert_eq!(s.status, "queued");
        }
        // Idempotent: a second completion is a no-op.
        assert_eq!(
            complete(&mut f, "t_now", *outcome, *cause),
            CompletionResult::AlreadyFinalized
        );
        assert_eq!(specialist_done_count(&f.board), *done as i64);
    }
}

#[test]
fn interrupted_job_on_aborted_build_is_cancelled_without_successor_or_wake() {
    let mut f = fixture();
    let job = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "a", true, false)
        .unwrap();
    launch_job(&mut f, &job, "t1", None);
    f.board
        .conn()
        .execute(
            "UPDATE builds SET status = 'aborted' WHERE id = ?1",
            [&f.build_id],
        )
        .unwrap();
    let CompletionResult::Completed(s) = complete(
        &mut f,
        "t1",
        TurnOutcome::Interrupted,
        Some(OutcomeCause::Shutdown),
    ) else {
        panic!()
    };
    assert_eq!(s.job_status.as_deref(), Some("cancelled"));
    assert!(s.successor_job_id.is_none());
    assert_eq!(specialist_done_count(&f.board), 0);
}

#[test]
fn completion_is_fenced_without_supervisor_lease() {
    let mut f = fixture();
    let job = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "a", true, false)
        .unwrap();
    launch_job(&mut f, &job, "t1", None);
    assert!(f.board.release_supervisor_lease("sup|me").unwrap());
    assert_eq!(
        complete(&mut f, "t1", TurnOutcome::Succeeded, None),
        CompletionResult::Fenced
    );
    let t = f.board.get_turn_run("t1").unwrap().unwrap();
    assert!(t.ended_at.is_none());
    assert_eq!(
        f.board
            .get_active_lease("worktree-write:alpha")
            .unwrap()
            .unwrap()
            .holder,
        job.id
    );
}

fn claim(board: &mut Board, target: &str) -> Vec<i64> {
    board
        .claim_wakes_for_target(target)
        .unwrap()
        .iter()
        .map(|w| w.id)
        .collect()
}

fn launch_lead(
    f: &mut Fixture,
    turn_id: &str,
    wakes: &[i64],
    resumed_from: Option<&str>,
    through: i64,
) -> std::result::Result<TurnRun, LaunchRefusal> {
    let mut delivery = PromptDelivery::new();
    delivery.set_through("alpha", through);
    let spec = LaunchSpec {
        capture: None,
        review_turns_interval: 0,
        turn_id,
        actor: "lead:alpha",
        build_id: Some(&f.build_id),
        runner: "claude",
        model: None,
        transcript_path: "runs/l.log",
        supervisor_holder: GUARD,
        lease_holder: Some("supervisor:abc"),
        resumed_from_turn_id: resumed_from,
        runner_session_id: None,
        session_source: None,
        prompt_delivery: Some(&delivery),
        claimed_wake_ids: wakes,
        specialist: None,
        resume: None,
    };
    f.board.launch_turn(&spec).unwrap()
}

fn wake_states(board: &Board) -> Vec<(i64, String, Option<String>)> {
    board
        .conn()
        .prepare("SELECT id, status, claimed_by_turn_id FROM wakes WHERE target = 'lead:alpha' ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test]
fn coordinator_outcome_table_and_owned_wakes() {
    for actor in ["lead:alpha", "feedback"] {
        for (outcome, resumed, requeue, ack) in [
            (TurnOutcome::Succeeded, false, false, true),
            (TurnOutcome::Failed, false, false, true),
            (TurnOutcome::TimedOut, true, false, true),
            (TurnOutcome::Interrupted, false, true, false),
            (TurnOutcome::Failed, true, true, false),
        ] {
            let mut f = fixture();
            f.board
                .post_message("alpha", None, "user", "hello", &[])
                .unwrap();
            // The user post enqueued a mention/user_message wake; add a timer wake (no message).
            f.board
                .enqueue_wake("lead:alpha", "timer", Some("alpha"), None)
                .unwrap();
            let claimed = claim(&mut f.board, "lead:alpha");
            assert_eq!(claimed.len(), 2);
            let through = f.board.latest_message_id("alpha").unwrap();
            if resumed {
                insert_turn(&f.board, "t_prev", None);
                f.board.conn().execute("UPDATE turn_runs SET actor='lead:alpha',build_id=?1,instance_id='lead:alpha' WHERE id='t_prev'",[&f.build_id]).unwrap();
            }
            f.board
                .acquire_lease("turn:lead:alpha", "supervisor:abc", 120)
                .unwrap();
            launch_lead(
                &mut f,
                "t_lead",
                &claimed,
                resumed.then_some("t_prev"),
                through,
            )
            .unwrap();
            if actor == "feedback" {
                // No role config exists: recovery must use persisted turn/job shape.
                f.board.conn().execute(
                "UPDATE turn_runs SET actor = 'feedback', instance_id='feedback', build_id = NULL WHERE id = 't_lead'",
                [],
            ).unwrap();
                f.board
                    .conn()
                    .execute(
                        "UPDATE wakes SET target = 'feedback',target_instance_id='feedback'",
                        [],
                    )
                    .unwrap();
                f.board.conn().execute("UPDATE leases SET resource = 'turn:feedback' WHERE resource = 'turn:lead:alpha'", []).unwrap();
            }
            // A wake arriving after launch is never owned by the older turn.
            let late = f
                .board
                .enqueue_wake(actor, "mention", Some("alpha"), None)
                .unwrap();
            let CompletionResult::Completed(s) = complete(&mut f, "t_lead", outcome, None) else {
                panic!()
            };
            let states: Vec<(i64, String, Option<String>)> = f.board.conn()
                .prepare("SELECT id, status, claimed_by_turn_id FROM wakes WHERE target = ?1 ORDER BY id")
                .unwrap().query_map(params![actor], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap().collect::<rusqlite::Result<_>>().unwrap();
            if actor == "feedback" {
                let notices: i64 = f.board.conn().query_row(
                    "SELECT count(*) FROM wakes WHERE target = 'director' AND reason = 'role_turn_failed'",
                    [], |r| r.get(0)).unwrap();
                assert_eq!(
                    notices,
                    i64::from(
                        matches!(outcome, TurnOutcome::Failed | TurnOutcome::TimedOut) && !requeue
                    )
                );
            }
            for (id, status, owner) in &states {
                if *id == late.id {
                    assert_eq!(status, "pending");
                    assert!(owner.is_none());
                } else if requeue {
                    assert_eq!(status, "pending", "{outcome:?}");
                    assert!(owner.is_none());
                } else {
                    assert_eq!(status, "done", "{outcome:?}");
                    assert_eq!(owner.as_deref(), Some("t_lead"));
                }
            }
            assert_eq!(s.cursors_acked, ack, "{outcome:?}");
            let cursor = f.board.get_cursor(actor, "alpha").unwrap();
            assert_eq!(cursor == through, ack, "{outcome:?}");
            assert!(
                f.board
                    .get_active_lease(&format!("turn:{actor}"))
                    .unwrap()
                    .is_none()
            );
        }
    }
}
#[test]
fn launch_rolls_back_on_stamp_mismatch_hold_or_fence() {
    let mut f = fixture();
    f.board
        .post_message("alpha", None, "user", "a", &[])
        .unwrap();
    f.board
        .enqueue_wake("lead:alpha", "timer", Some("alpha"), None)
        .unwrap();
    let claimed = claim(&mut f.board, "lead:alpha");
    // A claimed ID is externally completed before launch.
    f.board.complete_wakes(&claimed[..1]).unwrap();
    let res = launch_lead(&mut f, "t_bad", &claimed, None, 0);
    assert!(matches!(
        res,
        Err(LaunchRefusal::StampMismatch {
            expected: 2,
            stamped: 1
        })
    ));
    assert!(
        f.board.get_turn_run("t_bad").unwrap().is_none(),
        "no turn row"
    );
    assert_eq!(f.board.requeue_unstamped_wakes(&claimed).unwrap(), 1);
    let states = wake_states(&f.board);
    assert_eq!(states[1].1, "pending");
    assert!(states.iter().all(|(_, _, o)| o.is_none()));

    // A held turn of the build blocks every launch, including read-only specialists.
    f.board
        .conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, reconcile_hold)
             VALUES ('t_held', 'coder:alpha', ?1, 'claude', ?2, 'unverifiable')",
            params![f.build_id, now_rfc3339()],
        )
        .unwrap();
    let res = launch_lead(&mut f, "t_l2", &[], None, 0);
    assert!(matches!(res, Err(LaunchRefusal::Held(h)) if h.turn_id == "t_held"));
    let reviewer = f
        .board
        .enqueue_specialist_job(&f.build_id, "code-reviewer", None, "r", false, false)
        .unwrap();
    let spec = LaunchSpec {
        capture: None,
        review_turns_interval: 0,
        turn_id: "t_rev",
        actor: "code-reviewer:alpha",
        build_id: Some(&f.build_id),
        runner: "claude",
        model: None,
        transcript_path: "runs/r.log",
        supervisor_holder: GUARD,
        lease_holder: None,
        resumed_from_turn_id: None,
        runner_session_id: None,
        session_source: None,
        prompt_delivery: None,
        claimed_wake_ids: &[],
        specialist: Some(SpecialistLaunch {
            job_id: &reviewer.id,
            write_lease: None,
        }),
        resume: None,
    };
    assert!(matches!(
        f.board.launch_turn(&spec).unwrap(),
        Err(LaunchRefusal::Held(_))
    ));
    assert_eq!(
        f.board
            .get_specialist_job(&reviewer.id)
            .unwrap()
            .unwrap()
            .status,
        "queued"
    );
    // Fenced.
    f.board.release_supervisor_lease("sup|me").unwrap();
    assert!(matches!(
        f.board.launch_turn(&spec).unwrap(),
        Err(LaunchRefusal::Fenced)
    ));
}

fn snapshot(board: &Board) -> String {
    let mut out = String::new();
    for table in ["turn_runs", "specialist_jobs", "wakes", "leases", "builds"] {
        let mut stmt = board
            .conn()
            .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
            .unwrap();
        let cols = stmt.column_count();
        let rows = stmt
            .query_map([], |r| {
                let mut v = Vec::new();
                for i in 0..cols {
                    let val: rusqlite::types::Value = r.get(i)?;
                    v.push(format!("{val:?}"));
                }
                Ok(v.join("|"))
            })
            .unwrap();
        for r in rows {
            out.push_str(table);
            out.push_str(": ");
            out.push_str(&r.unwrap());
            out.push('\n');
        }
    }
    out
}

#[test]
fn legacy_and_ended_turn_repair_is_idempotent() {
    let mut f = fixture();
    // Legacy running job with no linked turn.
    let legacy = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "legacy", true, true)
        .unwrap();
    f.board
        .conn()
        .execute(
            "UPDATE specialist_jobs SET status = 'running' WHERE id = ?1",
            [&legacy.id],
        )
        .unwrap();
    f.board
        .acquire_lease("worktree-write:alpha", &legacy.id, 120)
        .unwrap();
    // Running job whose linked turn already ended `succeeded`.
    let ended = f
        .board
        .enqueue_specialist_job(&f.build_id, "tester", None, "test", false, true)
        .unwrap();
    f.board
        .conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, ended_at, outcome, exit_code)
             VALUES ('t_ended', 'tester:alpha', ?1, 'claude', ?2, ?2, 'succeeded', 0)",
            params![f.build_id, now_rfc3339()],
        )
        .unwrap();
    f.board
        .conn()
        .execute(
            "UPDATE specialist_jobs SET status = 'running', turn_id = 't_ended' WHERE id = ?1",
            [&ended.id],
        )
        .unwrap();
    // Running job whose linked turn ended `interrupted` (gets exactly one resume successor).
    let intr = f
        .board
        .enqueue_specialist_job(&f.build_id, "planner", None, "plan", false, true)
        .unwrap();
    f.board
        .conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, ended_at, outcome, outcome_cause, runner_session_id)
             VALUES ('t_intr', 'planner:alpha', ?1, 'claude', ?2, ?2, 'interrupted', 'shutdown', 'sess')",
            params![f.build_id, now_rfc3339()],
        )
        .unwrap();
    f.board
        .conn()
        .execute(
            "UPDATE specialist_jobs SET status = 'running', turn_id = 't_intr' WHERE id = ?1",
            [&intr.id],
        )
        .unwrap();

    let mut snaps = Vec::new();
    for _ in 0..3 {
        for job in f.board.running_jobs_needing_repair().unwrap() {
            f.board
                .repair_job_for_ended_turn(&job.id, Some(ctx("claude", None)), GUARD)
                .unwrap();
        }
        snaps.push(snapshot(&f.board));
    }
    assert_eq!(
        snaps[0], snaps[2],
        "state after run 1 equals state after run 3"
    );
    let l = f.board.get_specialist_job(&legacy.id).unwrap().unwrap();
    assert_eq!(l.status, "interrupted");
    let e = f.board.get_specialist_job(&ended.id).unwrap().unwrap();
    assert_eq!(e.status, "completed");
    let i = f.board.get_specialist_job(&intr.id).unwrap().unwrap();
    assert_eq!(i.status, "interrupted");
    let successors: i64 = f
        .board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM specialist_jobs WHERE retry_of_job_id = ?1 AND retry_mode = 'resume'",
            [&intr.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(successors, 1);
    // Legacy: 1 wake, ended-succeeded: 1 wake, interrupted: 0.
    assert_eq!(specialist_done_count(&f.board), 2);
    assert!(
        f.board
            .get_active_lease("worktree-write:alpha")
            .unwrap()
            .is_none()
    );
}

#[test]
fn running_wake_repair_and_stale_lease_cleanup() {
    let mut f = fixture();
    // Unowned running wake (claim then crash before launch).
    f.board
        .enqueue_wake("lead:alpha", "timer", Some("alpha"), None)
        .unwrap();
    claim(&mut f.board, "lead:alpha");
    // Owned by an ended interrupted turn, and by a held open turn.
    for (turn, ended, outcome, hold) in [
        ("t_int", true, Some("interrupted"), None),
        ("t_ok", true, Some("succeeded"), None),
        ("t_held", false, None, Some("x")),
    ] {
        f.board
            .conn()
            .execute(
                "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, ended_at, outcome, reconcile_hold)
                 VALUES (?1, 'lead:alpha', ?2, 'claude', ?3, CASE WHEN ?4 THEN ?3 END, ?5, ?6)",
                params![turn, f.build_id, now_rfc3339(), ended, outcome, hold],
            )
            .unwrap();
        let w = f
            .board
            .enqueue_wake("lead:alpha", "timer", Some("alpha"), None)
            .unwrap();
        f.board
            .conn()
            .execute(
                "UPDATE wakes SET status = 'running', claimed_by_turn_id = ?2 WHERE id = ?1",
                params![w.id, turn],
            )
            .unwrap();
    }
    let (requeued, completed) = f.board.repair_running_wakes(GUARD).unwrap();
    assert_eq!((requeued, completed), (2, 1));
    let states = wake_states(&f.board);
    assert_eq!(states[0].1, "pending");
    assert_eq!(states[1].1, "pending");
    assert_eq!(states[2].1, "done");
    assert_eq!(states[3].1, "running", "held owner untouched");

    // Lease cleanup.
    let job = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "a", true, false)
        .unwrap();
    for (res, holder) in [
        ("turn:lead:alpha", "supervisor:dead"),
        ("turn:director", "supervisor:live"),
        ("worktree-write:alpha", job.id.as_str()),
        ("worktree-write:beta", "merge:other"),
        ("merge:main", "merge:x"),
        ("ticket:T-1", "build:y"),
        ("worktree-write:gamma", "orphan-hold:t_held"),
    ] {
        f.board
            .conn()
            .execute(
                "INSERT INTO leases (resource, holder, expires_at, acquired_at) VALUES (?1, ?2, '2999-01-01T00:00:00+00:00', 'x')",
                params![res, holder],
            )
            .unwrap();
    }
    f.board
        .conn()
        .execute(
            "UPDATE turn_runs SET lease_holder = 'supervisor:live', actor = 'director', build_id = NULL WHERE id = 't_held'",
            [],
        )
        .unwrap();
    let removed = f.board.cleanup_stale_turn_leases(GUARD).unwrap();
    assert_eq!(
        removed, 2,
        "dead supervisor turn lease and the queued job's write lease"
    );
    for (res, present) in [
        ("turn:lead:alpha", false),
        ("turn:director", true),
        ("worktree-write:alpha", false),
        ("worktree-write:beta", true),
        ("merge:main", true),
        ("ticket:T-1", true),
        ("worktree-write:gamma", true),
    ] {
        assert_eq!(
            f.board.get_active_lease(res).unwrap().is_some(),
            present,
            "{res}"
        );
    }
}

#[test]
fn hold_placement_converts_leases_blocks_build_and_dedupes_escalation() {
    let mut f = fixture();
    let job = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "a", true, false)
        .unwrap();
    launch_job(&mut f, &job, "t1", None);
    for _ in 0..3 {
        assert!(
            f.board
                .place_hold("t1", "proc enumeration: EACCES", GUARD)
                .unwrap()
        );
    }
    let lease = f
        .board
        .get_active_lease("worktree-write:alpha")
        .unwrap()
        .unwrap();
    assert_eq!(lease.holder, "orphan-hold:t1");
    let build = f.board.get_build_by_slug("alpha").unwrap().unwrap();
    assert_eq!(build.status, "blocked");
    assert!(
        build
            .blocked_reason
            .unwrap()
            .starts_with("orphaned turn t1")
    );
    let posts: i64 = f
        .board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE channel_id = 'escalations' AND body LIKE '%t1%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(posts, 1);
    assert!(
        f.board
            .launch_hold("lead:alpha", Some(&f.build_id))
            .unwrap()
            .is_some()
    );

    // Proven dead later: normal completion releases the hold and unblocks.
    let CompletionResult::Completed(s) = complete(
        &mut f,
        "t1",
        TurnOutcome::Interrupted,
        Some(OutcomeCause::Orphaned),
    ) else {
        panic!()
    };
    assert_eq!(s.successor_mode, Some("resume"));
    assert!(
        f.board
            .get_active_lease("worktree-write:alpha")
            .unwrap()
            .is_none()
    );
    let build = f.board.get_build_by_slug("alpha").unwrap().unwrap();
    assert_eq!(build.status, "active");
    assert!(build.blocked_reason.is_none());
}

fn held_lead(f: &mut Fixture, turn: &str) {
    f.board
        .enqueue_wake("lead:alpha", "timer", Some("alpha"), None)
        .unwrap();
    let claimed = claim(&mut f.board, "lead:alpha");
    f.board
        .acquire_lease("turn:lead:alpha", "supervisor:abc", 120)
        .unwrap();
    launch_lead(f, turn, &claimed, None, 0).unwrap();
    f.board
        .place_hold(turn, "unverifiable pgid member", GUARD)
        .unwrap();
}

#[test]
fn reconcile_requests_refuse_apply_and_supersede() {
    // Refusal writes only the request rows and one notice.
    let mut f = fixture();
    held_lead(&mut f, "t_a");
    let (batch, reqs) = f
        .board
        .insert_reconcile_requests(&["t_a".to_string()], "user", "box rebooted")
        .unwrap();
    assert_eq!(reqs.len(), 1);
    assert!(
        f.board
            .insert_reconcile_requests(&["t_a".to_string()], "user", "dup")
            .is_err(),
        "one pending request per turn"
    );
    let before = snapshot(&f.board);
    let n = f
        .board
        .refuse_reconcile_batch(&batch, "{\"live\":[1]}", "refused: live", GUARD)
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(
        snapshot(&f.board),
        before,
        "nothing but requests and the notice changes"
    );
    assert_eq!(
        f.board.list_reconcile_requests(Some(&batch)).unwrap()[0].status,
        "refused"
    );

    // Apply on an unverifiable turn.
    let (_, reqs) = f
        .board
        .insert_reconcile_requests(&["t_a".to_string()], "user", "box rebooted")
        .unwrap();
    let res = f
        .board
        .apply_assume_dead(&reqs[0].id, &["EACCES".into()], None, GUARD)
        .unwrap();
    let ApplyResult::Applied(summary) = res else {
        panic!("{res:?}")
    };
    assert_eq!(summary.wakes_requeued, 1);
    let t = f.board.get_turn_run("t_a").unwrap().unwrap();
    assert_eq!(t.outcome.as_deref(), Some("interrupted"));
    assert_eq!(t.outcome_cause.as_deref(), Some("assumed-dead"));
    assert!(t.reconcile_hold.is_none());
    assert!(t.reconcile_note.unwrap().contains("box rebooted"));
    assert!(
        f.board
            .get_active_lease("turn:lead:alpha")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        f.board.get_build_by_slug("alpha").unwrap().unwrap().status,
        "active"
    );

    // CAS race: the turn resolved before apply rolls back and the request is superseded.
    let mut g = fixture();
    held_lead(&mut g, "t_b");
    let (_, reqs) = g
        .board
        .insert_reconcile_requests(&["t_b".to_string()], "user", "r")
        .unwrap();
    complete(
        &mut g,
        "t_b",
        TurnOutcome::Interrupted,
        Some(OutcomeCause::Orphaned),
    );
    let before = snapshot(&g.board);
    assert_eq!(
        g.board
            .apply_assume_dead(&reqs[0].id, &[], None, GUARD)
            .unwrap(),
        ApplyResult::Superseded
    );
    assert_eq!(snapshot(&g.board), before);
    assert_eq!(
        g.board
            .get_reconcile_request(&reqs[0].id)
            .unwrap()
            .unwrap()
            .status,
        "pending"
    );
    assert_eq!(g.board.supersede_resolved_requests(GUARD).unwrap(), 1);
    let r = g.board.get_reconcile_request(&reqs[0].id).unwrap().unwrap();
    assert_eq!(r.status, "superseded");
    assert!(r.result.unwrap().contains("orphaned"));
}

#[test]
fn delivery_record_roundtrip_and_cumulative_merge() {
    let mut d = PromptDelivery::new();
    d.set_through("x", 10);
    d.set_through("x", 7);
    d.add_cross([5, 3]);
    d.add_cross([3, 9]);
    assert_eq!(d.through("x"), Some(10));
    assert_eq!(d.cross, vec![3, 5, 9]);
    let parsed = PromptDelivery::parse(&d.to_json()).unwrap();
    assert_eq!(parsed, d);
    assert!(PromptDelivery::parse("{\"v\":2}").is_none());
    assert!(PromptDelivery::parse("not json").is_none());
}

fn launch_with_choice(f: &mut Fixture, turn_id: &str, from: &str, require_latest: bool) -> TurnRun {
    let mut fresh = PromptDelivery::new();
    fresh.set_through("alpha", 1);
    let mut resumed = PromptDelivery::new();
    resumed.set_through("alpha", 7);
    let spec = LaunchSpec {
        capture: None,
        review_turns_interval: 0,
        turn_id,
        actor: "lead:alpha",
        build_id: Some(&f.build_id),
        runner: "claude",
        model: None,
        transcript_path: "runs/l.log",
        supervisor_holder: GUARD,
        lease_holder: Some("supervisor:abc"),
        resumed_from_turn_id: None,
        runner_session_id: Some("fresh-sess"),
        session_source: Some(SessionSource::Preassigned),
        prompt_delivery: Some(&fresh),
        claimed_wake_ids: &[],
        specialist: None,
        resume: Some(ResumeChoice {
            from_turn_id: from,
            session_id: "old-sess",
            delivery: &resumed,
            require_latest,
        }),
    };
    f.board.launch_turn(&spec).unwrap().unwrap()
}

fn insert_lead_turn(board: &Board, id: &str, started: &str, ended: Option<&str>) {
    board
        .conn()
        .execute(
            "INSERT INTO turn_runs (id,build_id, actor, runner, started_at, ended_at, outcome, runner_session_id)
             VALUES (?1,(SELECT id FROM builds WHERE slug='alpha'), 'lead:alpha', 'claude', ?2, ?3, CASE WHEN ?3 IS NULL THEN NULL ELSE 'interrupted' END, 'old-sess')",
            params![id, started, ended],
        )
        .unwrap();
}

#[test]
fn launch_tx_picks_resume_only_while_the_candidate_is_still_valid() {
    let mut f = fixture();
    insert_lead_turn(
        &f.board,
        "t0",
        "2026-01-01T00:00:00Z",
        Some("2026-01-01T00:01:00Z"),
    );

    // Valid candidate: the tx picks the resumed variant.
    let t1 = launch_with_choice(&mut f, "t1", "t0", true);
    assert_eq!(t1.resumed_from_turn_id.as_deref(), Some("t0"));
    assert_eq!(t1.runner_session_id.as_deref(), Some("old-sess"));
    assert_eq!(t1.session_source.as_deref(), Some("resumed"));
    let d = PromptDelivery::parse(t1.prompt_delivery.as_deref().unwrap()).unwrap();
    assert_eq!(d.through("alpha"), Some(7));

    // Already resumed: a second launch from the same candidate falls back to fresh.
    let t2 = launch_with_choice(&mut f, "t2", "t0", false);
    assert_eq!(t2.resumed_from_turn_id, None);
    assert_eq!(t2.runner_session_id.as_deref(), Some("fresh-sess"));
    assert_eq!(t2.session_source.as_deref(), Some("preassigned"));
    let d = PromptDelivery::parse(t2.prompt_delivery.as_deref().unwrap()).unwrap();
    assert_eq!(d.through("alpha"), Some(1));

    // Unfinished candidate: fresh.
    insert_lead_turn(&f.board, "u0", "2026-01-02T00:00:00Z", None);
    let t3 = launch_with_choice(&mut f, "t3", "u0", false);
    assert_eq!(t3.resumed_from_turn_id, None);

    // Coordinator candidate superseded by a newer turn of the actor: fresh when
    // require_latest, resumed otherwise (specialists' parallel `--force` lineages).
    insert_lead_turn(
        &f.board,
        "c0",
        "2026-01-03T00:00:00Z",
        Some("2026-01-03T00:01:00Z"),
    );
    insert_lead_turn(
        &f.board,
        "c1",
        "2026-01-04T00:00:00Z",
        Some("2026-01-04T00:01:00Z"),
    );
    let t4 = launch_with_choice(&mut f, "t4", "c0", true);
    assert_eq!(t4.resumed_from_turn_id, None);
    let t5 = launch_with_choice(&mut f, "t5", "c1", true);
    // t3/t4 started after c1 (they use now()), so c1 is no longer the latest either.
    assert_eq!(t5.resumed_from_turn_id, None);
    let t6 = launch_with_choice(&mut f, "t6", "c0", false);
    assert_eq!(t6.resumed_from_turn_id.as_deref(), Some("c0"));
}

fn complete_with_error(f: &mut Fixture, turn_id: &str, outcome: TurnOutcome) -> CompletionResult {
    f.board
        .complete_turn(&CompletionInput {
            coordinator_failure: None,
            turn_id: turn_id.into(),
            classified: Classified::new(outcome, None, Some(1)),
            duration_ms: 1000,
            transcript_path: None,
            usage: None,
            tail_excerpt: String::new(),
            primary_tail_excerpt: String::new(),
            error: Some("unknown session".into()),
            supervisor_holder: GUARD.map(str::to_string),
            resume_ctx: Some(ctx("claude", None)),
            note: None,
        })
        .unwrap()
}

fn escalation_count(board: &Board) -> i64 {
    board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE channel_id = 'escalations'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

/// D1 (#716), pre-T-29 rows: a resume failure (resumed + `failed`) requeues coordinator wakes
/// for a forced fresh turn without escalating; a non-resumed failure keeps today's escalation.
#[test]
fn d1_coordinator_resume_failure_requeues_without_escalation() {
    for (actor, resumed, escalates, requeued) in [
        ("lead:alpha", true, false, true),
        ("lead:alpha", false, true, false),
        ("director", true, false, true),
    ] {
        let mut f = fixture();
        f.board.enqueue_wake(actor, "timer", None, None).unwrap();
        let claimed = claim(&mut f.board, actor);
        if resumed {
            insert_turn(&f.board, "t_prev", None);
            f.board.conn().execute("UPDATE turn_runs SET actor=?1,build_id=(SELECT build_id FROM instances WHERE id=?1),instance_id=?1 WHERE id='t_prev'",[actor]).unwrap();
        }
        let mut delivery = PromptDelivery::new();
        delivery.set_through("general", 0);
        let spec = LaunchSpec {
            capture: None,
            review_turns_interval: 0,
            turn_id: "t_now",
            actor,
            build_id: actor.starts_with("lead:").then_some(f.build_id.as_str()),
            runner: "claude",
            model: None,
            transcript_path: "runs/d.log",
            supervisor_holder: GUARD,
            lease_holder: Some("supervisor:abc"),
            resumed_from_turn_id: resumed.then_some("t_prev"),
            runner_session_id: None,
            session_source: None,
            prompt_delivery: Some(&delivery),
            claimed_wake_ids: &claimed,
            specialist: None,
            resume: None,
        };
        f.board.launch_turn(&spec).unwrap().unwrap();
        let before = escalation_count(&f.board);
        let CompletionResult::Completed(s) =
            complete_with_error(&mut f, "t_now", TurnOutcome::Failed)
        else {
            panic!()
        };
        assert_eq!(s.resume_failure, resumed, "{actor}/{resumed}");
        assert_eq!(
            escalation_count(&f.board) - before,
            escalates as i64,
            "{actor}/{resumed}"
        );
        assert_eq!(s.wakes_requeued, requeued as usize, "{actor}/{resumed}");
        assert_eq!(s.cursors_acked, !requeued, "{actor}/{resumed}");
    }
}

/// D1: a specialist lineage interrupted → resumed → resume failure → `fresh_retry` → success
/// enqueues exactly one `specialist_done`, only after the lineage ends.
#[test]
fn d1_specialist_lineage_with_resume_failure_enqueues_exactly_one_wake() {
    let mut f = fixture();
    let job = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "assignment", true, false)
        .unwrap();
    launch_job(&mut f, &job, "t1", None);
    let CompletionResult::Completed(s1) = complete(
        &mut f,
        "t1",
        TurnOutcome::Interrupted,
        Some(OutcomeCause::Shutdown),
    ) else {
        panic!()
    };
    assert_eq!(s1.successor_mode, Some("resume"));
    assert_eq!(specialist_done_count(&f.board), 0);
    let resume_job = f
        .board
        .get_specialist_job(s1.successor_job_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(
        resume_job.resume_of_job_id.as_deref(),
        Some(job.id.as_str())
    );

    launch_job(&mut f, &resume_job, "t2", Some("t1"));
    let CompletionResult::Completed(s2) = complete(&mut f, "t2", TurnOutcome::Failed, None) else {
        panic!()
    };
    assert!(s2.resume_failure);
    assert_eq!(s2.successor_mode, Some("fresh_retry"));
    assert_eq!(specialist_done_count(&f.board), 0, "lineage not ended yet");
    assert_eq!(
        escalation_count(&f.board),
        0,
        "a resume failure never escalates"
    );
    let retry = f
        .board
        .get_specialist_job(s2.successor_job_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(retry.prompt, "assignment", "the retry keeps the assignment");
    assert!(retry.resume_of_job_id.is_none());

    launch_job(&mut f, &retry, "t3", None);
    let CompletionResult::Completed(s3) = complete(&mut f, "t3", TurnOutcome::Failed, None) else {
        panic!()
    };
    // A failed fresh retry ends the lineage: no second retry, exactly one wake.
    assert!(s3.successor_job_id.is_none());
    assert_eq!(specialist_done_count(&f.board), 1);
    assert_eq!(
        f.board
            .get_specialist_job(&retry.id)
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );
}

fn launch_job_resuming(f: &mut Fixture, job: &SpecialistJob, turn_id: &str, from: &str) -> TurnRun {
    let delivery = PromptDelivery {
        launch_hwm: Some(0),
        ..PromptDelivery::new()
    };
    let spec = LaunchSpec {
        capture: None,
        review_turns_interval: 0,
        turn_id,
        actor: "coder:alpha",
        build_id: Some(&f.build_id),
        runner: "claude",
        model: None,
        transcript_path: "runs/x.log",
        supervisor_holder: GUARD,
        lease_holder: None,
        resumed_from_turn_id: None,
        runner_session_id: Some("fresh"),
        session_source: Some(SessionSource::Preassigned),
        prompt_delivery: Some(&delivery),
        claimed_wake_ids: &[],
        specialist: Some(SpecialistLaunch {
            job_id: &job.id,
            write_lease: None,
        }),
        resume: Some(ResumeChoice {
            from_turn_id: from,
            session_id: &format!("sess-{from}"),
            delivery: &delivery,
            require_latest: false,
        }),
    };
    f.board.launch_turn(&spec).unwrap().unwrap()
}

/// `--force` parallel: two interrupted `coder` jobs each get a successor linked to its own
/// predecessor, and each resumes its own turn's session (no "latest turn" rule for specialists).
#[test]
fn job_txn_force_parallel_successors_resume_their_own_sessions() {
    let mut f = fixture();
    let a = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "a", false, true)
        .unwrap();
    let b = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "b", false, true)
        .unwrap();
    // Read-only launches (no write lease) so both run in parallel.
    for (job, turn) in [(&a, "ta"), (&b, "tb")] {
        let session = format!("sess-{turn}");
        let spec = LaunchSpec {
            capture: None,
            review_turns_interval: 0,
            turn_id: turn,
            actor: "coder:alpha",
            build_id: Some(&f.build_id),
            runner: "claude",
            model: None,
            transcript_path: "runs/x.log",
            supervisor_holder: GUARD,
            lease_holder: None,
            resumed_from_turn_id: None,
            runner_session_id: Some(&session),
            session_source: Some(SessionSource::Preassigned),
            prompt_delivery: None,
            claimed_wake_ids: &[],
            specialist: Some(SpecialistLaunch {
                job_id: &job.id,
                write_lease: None,
            }),
            resume: None,
        };
        f.board.launch_turn(&spec).unwrap().unwrap();
    }
    let report = |board: &mut Board, turn: &str| {
        board.post_message_with_options(
            "alpha",
            None,
            "coder:alpha",
            "report",
            &[],
            PostOptions {
                author_turn: Some(turn),
                ..Default::default()
            },
        )
    };
    assert!(report(&mut f.board, "bogus").is_err());
    let msg = report(&mut f.board, "ta").unwrap();
    assert_eq!(
        f.board
            .conn()
            .query_row(
                "SELECT author_instance_id FROM messages WHERE id=? AND author_turn_id='ta'",
                [msg.id],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        format!("coder:{}", a.id)
    );
    assert!(
        f.board
            .list_pending_wakes(Some("lead:alpha"))
            .unwrap()
            .is_empty()
    );
    let mut succ = Vec::new();
    for turn in ["ta", "tb"] {
        let CompletionResult::Completed(s) = complete(
            &mut f,
            turn,
            TurnOutcome::Interrupted,
            Some(OutcomeCause::Shutdown),
        ) else {
            panic!()
        };
        succ.push(
            f.board
                .get_specialist_job(&s.successor_job_id.unwrap())
                .unwrap()
                .unwrap(),
        );
    }
    assert!(report(&mut f.board, "ta").is_err());
    for (root, child) in [(&a, &succ[0]), (&b, &succ[1])] {
        assert_eq!(
            f.board
                .conn()
                .query_row(
                    "SELECT instance_id FROM specialist_jobs WHERE id=?",
                    [&child.id],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            format!("coder:{}", root.id)
        );
    }
    assert_eq!(succ[0].resume_of_job_id.as_deref(), Some(a.id.as_str()));
    assert_eq!(succ[1].resume_of_job_id.as_deref(), Some(b.id.as_str()));
    assert_eq!(succ[0].prompt, "a");
    assert_eq!(succ[1].prompt, "b");
    // Resume b first: a's (older) candidate must still resume its own session.
    let rb = launch_job_resuming(&mut f, &succ[1], "rb", "tb");
    let ra = launch_job_resuming(&mut f, &succ[0], "ra", "ta");
    assert_eq!(rb.resumed_from_turn_id.as_deref(), Some("tb"));
    assert_eq!(rb.runner_session_id.as_deref(), Some("sess-tb"));
    assert_eq!(ra.resumed_from_turn_id.as_deref(), Some("ta"));
    assert_eq!(ra.runner_session_id.as_deref(), Some("sess-ta"));
    assert_eq!(specialist_done_count(&f.board), 0);
}

/// A queued resume successor of a build that merged before dispatch is cancelled: no turn,
/// no successor and no `specialist_done` wake; a second cancel is a no-op.
#[test]
fn job_txn_merged_build_queued_resume_is_cancelled_without_wake() {
    let mut f = fixture();
    let job = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "assignment", true, false)
        .unwrap();
    launch_job(&mut f, &job, "t1", None);
    let CompletionResult::Completed(s) = complete(
        &mut f,
        "t1",
        TurnOutcome::Interrupted,
        Some(OutcomeCause::Shutdown),
    ) else {
        panic!()
    };
    let succ = s.successor_job_id.unwrap();
    f.board
        .conn()
        .execute(
            "UPDATE builds SET status = 'merged' WHERE id = ?1",
            params![f.build_id],
        )
        .unwrap();
    assert!(
        f.board
            .cancel_queued_job(&succ, "build already finished")
            .unwrap()
    );
    assert!(!f.board.cancel_queued_job(&succ, "again").unwrap());
    let j = f.board.get_specialist_job(&succ).unwrap().unwrap();
    assert_eq!(j.status, "cancelled");
    assert!(j.turn_id.is_none());
    assert_eq!(specialist_done_count(&f.board), 0);
}

#[test]
fn visibility_markers_cover_every_lineage_mode_and_turn_state() {
    let job = |mode: Option<&str>, prev: Option<&str>| SpecialistJob {
        instance_id: String::new(),
        change_id: None,
        id: "job_b".into(),
        retry_mode: mode.map(str::to_string),
        retry_of_job_id: prev.map(str::to_string),
        resume_of_job_id: (mode == Some("resume")).then(|| "job_a".to_string()),
        ..Default::default()
    };
    assert_eq!(job(None, None).lineage_marker(), None);
    assert_eq!(
        job(Some("resume"), Some("job_a"))
            .lineage_marker()
            .as_deref(),
        Some("↻ resumes job_a")
    );
    assert_eq!(
        job(Some("fresh_retry"), Some("job_a"))
            .lineage_marker()
            .as_deref(),
        Some("⟲ fresh retry of job_a (resume failed)")
    );
    assert_eq!(
        job(Some("fresh_continuation"), Some("job_a"))
            .lineage_marker()
            .as_deref(),
        Some("→ fresh continuation of job_a")
    );

    let mut t = TurnRun {
        id: "trn_b".into(),
        ..Default::default()
    };
    assert_eq!(t.resume_marker(), None);
    assert_eq!(t.outcome_label(), "running");
    t.resumed_from_turn_id = Some("trn_a".into());
    assert_eq!(t.resume_marker().as_deref(), Some("↻ resumed from trn_a"));
    t.reconcile_hold = Some("pid 9: environ: Input/output error".into());
    assert_eq!(t.outcome_label(), "held");
    t.ended_at = Some("2026-12-05T00:00:00Z".into());
    assert_eq!(t.outcome_label(), "ended");
    t.outcome = Some("interrupted".into());
    assert_eq!(t.outcome_label(), "interrupted");
    t.outcome_cause = Some("assumed-dead".into());
    assert_eq!(t.outcome_label(), "interrupted/assumed-dead");
}

/// CP5 leftovers: `ab spawn coder --prompt new` (a resume job with an updated assignment) whose
/// resume fails gets a `fresh_retry` that keeps the NEW assignment. A restart between the failure
/// and the retry (acceptance (d)) loses nothing: after reopening the Board the retry is still
/// queued, linked and fresh, there is no second successor and no wake, and it then runs fresh
/// and ends the lineage with exactly one `specialist_done`.
#[test]
fn prompt_survives_into_fresh_retry_and_restart_between_failure_and_retry_keeps_it() {
    let mut f = fixture();
    let job = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "original", true, false)
        .unwrap();
    launch_job(&mut f, &job, "t1", None);
    let CompletionResult::Completed(s1) = complete(&mut f, "t1", TurnOutcome::TimedOut, None)
    else {
        panic!()
    };
    assert!(
        s1.successor_job_id.is_none(),
        "a timeout waits for the Lead"
    );
    // The Lead's `ab spawn coder --prompt "new direction"` (resume with Updated Assignment).
    let resume = f
        .board
        .enqueue_specialist_job_with_lineage(
            &f.build_id,
            "coder",
            None,
            "new direction",
            true,
            false,
            Some((&job.id, RetryMode::Resume)),
            true,
            None,
        )
        .unwrap();
    launch_job_resuming(&mut f, &resume, "t2", "t1");
    let CompletionResult::Completed(s2) = complete(&mut f, "t2", TurnOutcome::Failed, None) else {
        panic!()
    };
    assert!(s2.resume_failure);
    assert_eq!(s2.successor_mode, Some("fresh_retry"));
    let retry_id = s2.successor_job_id.clone().unwrap();
    let done_before = specialist_done_count(&f.board);

    // Restart: drop and reopen the Board from the same file.
    let db = f._dir.path().join("board.db");
    let Fixture {
        _dir,
        board,
        build_id,
    } = f;
    drop(board);
    let mut f = Fixture {
        board: Board::open_and_init(&db).unwrap(),
        _dir,
        build_id,
    };
    let retry = f.board.get_specialist_job(&retry_id).unwrap().unwrap();
    assert_eq!(retry.status, "queued", "the retry survives the restart");
    assert_eq!(
        retry.prompt, "new direction",
        "--prompt survives into fresh_retry"
    );
    assert!(retry.assignment_updated);
    assert_eq!(retry.thread_id, None);
    assert_eq!(retry.retry_of_job_id.as_deref(), Some(resume.id.as_str()));
    assert_eq!(retry.retry_mode.as_deref(), Some("fresh_retry"));
    assert!(retry.resume_of_job_id.is_none(), "it runs fresh");
    assert_eq!(
        f.board
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM specialist_jobs WHERE retry_of_job_id = ?1",
                params![resume.id],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1,
        "no second successor"
    );
    assert_eq!(specialist_done_count(&f.board), done_before, "no wake yet");
    launch_job(&mut f, &retry, "t3", None);
    let CompletionResult::Completed(s3) = complete(&mut f, "t3", TurnOutcome::Succeeded, None)
    else {
        panic!()
    };
    assert!(s3.successor_job_id.is_none());
    assert_eq!(specialist_done_count(&f.board), done_before + 1);
    assert_eq!(escalation_count(&f.board), 0);
}

// --- ADR 013 soft review notice -------------------------------------------------------------

fn review_fixture(budget: i64) -> Fixture {
    let (dir, mut board) = temp_board();
    let b = board
        .create_build(
            "alpha",
            None,
            "main",
            "ab/alpha",
            "/tmp/alpha",
            None,
            budget,
        )
        .unwrap();
    board
        .take_over_supervisor_lease(None, "sup|me", 30)
        .unwrap();
    Fixture {
        _dir: dir,
        board,
        build_id: b.id,
    }
}

/// Launches one counted Lead turn (no claimed wakes) at `interval`, then completes it.
fn try_counted_turn(
    f: &mut Fixture,
    turn_id: &str,
    wakes: &[i64],
    interval: i64,
) -> std::result::Result<TurnRun, LaunchRefusal> {
    let delivery = PromptDelivery::new();
    let spec = LaunchSpec {
        capture: None,
        review_turns_interval: interval,
        turn_id,
        actor: "lead:alpha",
        build_id: Some(&f.build_id),
        runner: "claude",
        model: None,
        transcript_path: "runs/l.log",
        supervisor_holder: GUARD,
        lease_holder: Some("supervisor:abc"),
        resumed_from_turn_id: None,
        runner_session_id: None,
        session_source: None,
        prompt_delivery: Some(&delivery),
        claimed_wake_ids: wakes,
        specialist: None,
        resume: None,
    };
    let res = f.board.launch_turn(&spec).unwrap();
    if res.is_ok() {
        complete(f, turn_id, TurnOutcome::Succeeded, None);
    }
    res
}

/// Runs counted turns until the build reaches `target` turns used.
fn run_turns_to(f: &mut Fixture, target: i64, interval: i64) {
    loop {
        let used = turns_used(&f.board);
        if used >= target {
            break;
        }
        let id = format!("t_rev_{}", used + 1);
        try_counted_turn(f, &id, &[], interval).unwrap();
        let b = f.board.get_build_by_slug("alpha").unwrap().unwrap();
        assert_eq!(b.status, "active", "a review mark never pauses the build");
        assert!(b.blocked_reason.is_none());
    }
}

fn turns_used(board: &Board) -> i64 {
    board
        .get_build_by_slug("alpha")
        .unwrap()
        .unwrap()
        .turns_used
}

/// `(id, body)` of every review notice in `#escalations`.
fn review_notices(board: &Board) -> Vec<(i64, String)> {
    board
        .conn()
        .prepare(
            "SELECT id, body FROM messages WHERE channel_id = 'escalations'
             AND body LIKE '%Review whether it is making progress%' ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test]
fn is_review_mark_table() {
    for (used, budget, interval, want) in [
        (25, 75, 25, true),
        (50, 75, 25, true),
        (75, 75, 25, false),
        (100, 75, 25, false),
        (24, 75, 25, false),
        (26, 75, 25, false),
        (25, 75, 0, false),
        (25, 75, -5, false),
        (0, 75, 25, false),
        (25, 20, 25, false),
        (1, 2, 1, true),
    ] {
        assert_eq!(
            is_review_mark(used, budget, interval),
            want,
            "used={used} budget={budget} interval={interval}"
        );
    }
}

#[test]
fn review_notice_body_mentions_only_director() {
    let body = review_notice_body("alpha", "alpha", 25, 75);
    assert!(body.starts_with("@director "));
    // ADR 028: the notice names the build's actual channel, in either naming form.
    assert!(body.contains("Check `#alpha`."), "{body}");
    assert!(review_notice_body("alpha", "build-alpha", 25, 75).contains("Check `#build-alpha`."));
    assert!(body.contains("Build `alpha` has used 25/75 turns."));
    assert!(body.contains("it keeps running"));
    assert!(!body.contains("@lead"));
}

#[test]
fn review_notice_fires_once_at_25_and_50_with_budget_75() {
    let mut f = review_fixture(75);
    run_turns_to(&mut f, 75, 25);
    assert_eq!(turns_used(&f.board), 75);
    let notices = review_notices(&f.board);
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(notices[0].1.contains("25/75"));
    assert!(notices[1].1.contains("50/75"));
    assert!(notices.iter().all(|(_, b)| !b.contains("75/75")));
    let author: String = f
        .board
        .conn()
        .query_row(
            "SELECT author FROM messages WHERE id = ?1",
            params![notices[0].0],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(author, "system");
}

#[test]
fn review_notice_disabled_when_interval_zero() {
    let mut f = review_fixture(75);
    run_turns_to(&mut f, 30, 0);
    assert!(review_notices(&f.board).is_empty());
    assert_eq!(escalation_count(&f.board), 0);
}

#[test]
fn review_notice_hot_reloaded_interval_applies_to_next_launch() {
    let mut f = review_fixture(75);
    run_turns_to(&mut f, 2, 2);
    assert_eq!(review_notices(&f.board).len(), 1);
    // Disabled mid-build: mark 4 does not fire.
    run_turns_to(&mut f, 5, 0);
    assert_eq!(review_notices(&f.board).len(), 1);
    // A new interval applies from the next launch, without retroactive catch-up.
    run_turns_to(&mut f, 8, 3);
    let notices = review_notices(&f.board);
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(notices[1].1.contains("6/75"));
}

#[test]
fn review_notice_not_duplicated_after_reopen() {
    let mut f = review_fixture(75);
    run_turns_to(&mut f, 25, 25);
    assert_eq!(review_notices(&f.board).len(), 1);
    let db = f._dir.path().join("board.db");
    let Fixture {
        _dir: dir,
        board,
        build_id,
    } = f;
    drop(board);
    let mut board = Board::open_and_init(&db).unwrap();
    board
        .take_over_supervisor_lease(None, "sup|me", 30)
        .unwrap();
    let mut f = Fixture {
        _dir: dir,
        board,
        build_id,
    };
    assert_eq!(review_notices(&f.board).len(), 1);
    run_turns_to(&mut f, 26, 25);
    assert_eq!(review_notices(&f.board).len(), 1);
}

#[test]
fn refused_launch_at_mark_posts_no_notice() {
    let mut f = review_fixture(75);
    run_turns_to(&mut f, 24, 25);
    f.board
        .enqueue_wake("lead:alpha", "timer", Some("alpha"), None)
        .unwrap();
    let claimed = claim(&mut f.board, "lead:alpha");
    // Completed externally before launch: the stamp check refuses the launch.
    f.board.complete_wakes(&claimed).unwrap();
    let res = try_counted_turn(&mut f, "t_refused", &claimed, 25);
    assert!(matches!(res, Err(LaunchRefusal::StampMismatch { .. })));
    assert_eq!(turns_used(&f.board), 24);
    assert!(review_notices(&f.board).is_empty());
    assert_eq!(escalation_count(&f.board), 0);

    run_turns_to(&mut f, 25, 25);
    let notices = review_notices(&f.board);
    assert_eq!(notices.len(), 1);
    assert!(notices[0].1.contains("25/75"));
}

#[test]
fn top_up_does_not_refire_fired_marks() {
    let mut f = review_fixture(30);
    run_turns_to(&mut f, 30, 25);
    assert_eq!(review_notices(&f.board).len(), 1);
    f.board.add_build_budget("alpha", 45).unwrap();
    run_turns_to(&mut f, 50, 25);
    let notices = review_notices(&f.board);
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(notices[0].1.contains("25/30"));
    assert!(notices[1].1.contains("50/75"));
}

#[test]
fn top_up_below_mark_enables_later_mark() {
    let mut f = review_fixture(70);
    run_turns_to(&mut f, 60, 25);
    assert_eq!(review_notices(&f.board).len(), 2);
    f.board.add_build_budget("alpha", 30).unwrap();
    run_turns_to(&mut f, 75, 25);
    let notices = review_notices(&f.board);
    assert_eq!(notices.len(), 3, "{notices:?}");
    assert!(notices[2].1.contains("75/100"));
}

#[test]
fn review_notice_wakes_director_not_lead() {
    let mut f = review_fixture(75);
    run_turns_to(&mut f, 24, 25);
    let lead_wakes_before = wake_states(&f.board).len();
    run_turns_to(&mut f, 25, 25);
    let notices = review_notices(&f.board);
    assert_eq!(notices.len(), 1);
    let msg_id = notices[0].0;
    let targets: Vec<(String, String)> = f
        .board
        .conn()
        .prepare("SELECT target, status FROM wakes WHERE message_id = ?1")
        .unwrap()
        .query_map(params![msg_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        targets,
        vec![("director".to_string(), "pending".to_string())],
        "exactly one Director wake for the notice"
    );
    assert_eq!(wake_states(&f.board).len(), lead_wakes_before);
}

// --- ADR 009 amendment: per-spawn requests across successors and launch capture ------------

fn spawn_req() -> crate::runner_overrides::PartialRunnerOverride {
    crate::runner_overrides::PartialRunnerOverride {
        runner: Some("codex".into()),
        model: Some("m2".into()),
        args: None,
    }
}

fn complete_with_ctx(
    f: &mut Fixture,
    turn_id: &str,
    outcome: TurnOutcome,
    cause: Option<OutcomeCause>,
    resume_ctx: ResumeContext,
) -> CompletionResult {
    f.board
        .complete_turn(&CompletionInput {
            coordinator_failure: None,
            turn_id: turn_id.into(),
            classified: Classified::new(outcome, cause, Some(0)),
            duration_ms: 1000,
            transcript_path: None,
            usage: None,
            tail_excerpt: String::new(),
            primary_tail_excerpt: String::new(),
            error: None,
            supervisor_holder: GUARD.map(str::to_string),
            resume_ctx: Some(resume_ctx),
            note: None,
        })
        .unwrap()
}

#[test]
fn spawn_override_carries_into_resume_fresh_retry_and_fresh_continuation_successors() {
    let mut f = fixture();
    let req = spawn_req();
    let job = f
        .board
        .enqueue_specialist_job_with_lineage(
            &f.build_id,
            "coder",
            None,
            "assignment",
            true,
            false,
            None,
            false,
            Some(&req),
        )
        .unwrap();
    assert_eq!(job.spawn_override.as_ref(), Some(&req));

    // Interrupted + resumable -> `resume` successor keeps the request.
    launch_job(&mut f, &job, "t1", None);
    let CompletionResult::Completed(s1) = complete(
        &mut f,
        "t1",
        TurnOutcome::Interrupted,
        Some(OutcomeCause::Shutdown),
    ) else {
        panic!()
    };
    assert_eq!(s1.successor_mode, Some("resume"));
    let resume = f
        .board
        .get_specialist_job(s1.successor_job_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(resume.spawn_override.as_ref(), Some(&req));

    // Failed resume -> `fresh_retry` successor keeps it.
    launch_job_resuming(&mut f, &resume, "t2", "t1");
    let CompletionResult::Completed(s2) = complete(&mut f, "t2", TurnOutcome::Failed, None) else {
        panic!()
    };
    assert_eq!(s2.successor_mode, Some("fresh_retry"));
    let retry = f
        .board
        .get_specialist_job(s2.successor_job_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(retry.spawn_override.as_ref(), Some(&req));

    // Interrupted but not resumable -> `fresh_continuation` successor keeps it.
    launch_job(&mut f, &retry, "t3", None);
    let CompletionResult::Completed(s3) = complete_with_ctx(
        &mut f,
        "t3",
        TurnOutcome::Interrupted,
        Some(OutcomeCause::Shutdown),
        ctx("agy", None),
    ) else {
        panic!()
    };
    assert_eq!(s3.successor_mode, Some("fresh_continuation"));
    let cont = f
        .board
        .get_specialist_job(s3.successor_job_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(cont.spawn_override.as_ref(), Some(&req));

    // A job without a request stays without one.
    let plain = f
        .board
        .enqueue_specialist_job(&f.build_id, "tester", None, "p", false, false)
        .unwrap();
    assert_eq!(plain.spawn_override, None);
}

fn captured_spec<'a>(
    build_id: &'a str,
    job_id: &'a str,
    turn_id: &'a str,
    target: crate::runner_overrides::RunnerTarget<'a>,
    cfg: &'a ResolvedRoleRunner,
    expected: &'a ResolvedRoleRunner,
) -> LaunchSpec<'a> {
    LaunchSpec {
        capture: Some(RunnerCapture {
            target,
            config_runner: cfg,
            expected,
            director_fallback: None,
        }),
        review_turns_interval: 0,
        turn_id,
        actor: "coder:alpha",
        build_id: Some(build_id),
        runner: &expected.runner,
        model: expected.model.as_deref(),
        transcript_path: "runs/x.log",
        supervisor_holder: GUARD,
        lease_holder: None,
        resumed_from_turn_id: None,
        runner_session_id: None,
        session_source: None,
        prompt_delivery: None,
        claimed_wake_ids: &[],
        specialist: Some(SpecialistLaunch {
            job_id,
            write_lease: None,
        }),
        resume: None,
    }
}

fn set_build_row(
    f: &mut Fixture,
    scope: &str,
    runner: Option<&str>,
    model: Option<&str>,
    args: Option<&[&str]>,
) {
    f.board
        .set_build_runner_override(
            &crate::board::overrides::NewBuildRunnerOverride {
                build_id: f.build_id.clone(),
                scope: scope.into(),
                partial: crate::runner_overrides::PartialRunnerOverride {
                    runner: runner.map(str::to_string),
                    model: model.map(str::to_string),
                    args: args.map(|a| a.iter().map(|s| s.to_string()).collect()),
                },
                ttl_seconds: None,
                reason: String::new(),
            },
            "director",
        )
        .unwrap();
}

/// R5: preview and capture share one target. A per-build row added between them that changes
/// the runner, or only the args, refuses with `RunnerChanged` and writes no turn row; a
/// value-identical row launches normally and its provenance comes from the in-tx capture.
#[test]
fn launch_capture_refuses_build_layer_races_and_records_provenance_from_the_capture() {
    let cfg = ResolvedRoleRunner {
        runner: "claude".into(),
        model: Some("m1".into()),
        args: vec!["--cfg".into()],
    };
    let req = crate::runner_overrides::PartialRunnerOverride {
        runner: None,
        model: Some("m1".into()),
        args: None,
    };
    for (case, runner, model, args, expect_changed) in [
        ("runner change", Some("codex"), None, None, true),
        ("args-only change", None, None, Some(&["--other"][..]), true),
        ("value-identical row", None, Some("m1"), None, false),
    ] {
        let mut f = fixture();
        let job = f
            .board
            .enqueue_specialist_job_with_lineage(
                &f.build_id,
                "coder",
                None,
                "p",
                true,
                false,
                None,
                false,
                Some(&req),
            )
            .unwrap();
        let build_id = f.build_id.clone();
        let target = crate::runner_overrides::RunnerTarget::build("coder", &build_id, Some(&req));
        let expected = f
            .board
            .preview_effective_runner(&target, &cfg)
            .unwrap()
            .runner;
        assert_eq!(expected, cfg, "{case}: the spawn request matches config");
        // The Director adds a per-build `coder` row between preview and capture.
        set_build_row(&mut f, "coder", runner, model, args);
        let spec = captured_spec(&build_id, &job.id, "t1", target, &cfg, &expected);
        let res = f.board.launch_turn_captured(&spec).unwrap();
        if expect_changed {
            assert!(
                matches!(res, Err(LaunchRefusal::RunnerChanged)),
                "{case}: {res:?}"
            );
            assert!(f.board.get_turn_run("t1").unwrap().is_none(), "{case}");
            assert_eq!(
                f.board.get_specialist_job(&job.id).unwrap().unwrap().status,
                "queued",
                "{case}"
            );
        } else {
            let launched = res.unwrap_or_else(|r| panic!("{case}: {r:?}"));
            assert_eq!(launched.turn.runner, "claude");
            assert_eq!(launched.turn.model.as_deref(), Some("m1"));
            assert_eq!(launched.turn.runner_args, vec!["--cfg".to_string()]);
            let layers = launched.turn.override_layers.clone().unwrap();
            assert_eq!(layers.build, vec!["coder".to_string()], "{case}");
            assert_eq!(layers.spawn, Some(req.clone()));
            assert_eq!(launched.effective.unwrap().layers(), Some(layers));
        }
    }
}

#[test]
fn repo_role_hold_is_actor_scoped_without_configuration() {
    let mut f = fixture();
    f.board
        .conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, runner, started_at, reconcile_hold, lease_holder)
         VALUES ('t_custom', 'feedback', 'claude', ?1, 'unverifiable', 'supervisor:old')",
            params![now_rfc3339()],
        )
        .unwrap();
    assert!(f.board.launch_hold("feedback", None).unwrap().is_some());
    for actor in ["director", "other"] {
        assert!(f.board.launch_hold(actor, None).unwrap().is_none());
    }
    let held = f.board.held_turns(HoldScope::Actor("feedback")).unwrap();
    assert_eq!(held.len(), 1);
    let tx = f.board.write_tx().unwrap();
    assert_eq!(
        turn_lease_slots(&tx, &held[0]).unwrap(),
        vec![("turn:feedback".into(), Some("supervisor:old".into()))]
    );
}

fn launch_chat(
    f: &mut Fixture,
    turn_id: &str,
    wakes: &[i64],
) -> std::result::Result<TurnRun, LaunchRefusal> {
    let spec = LaunchSpec {
        capture: None,
        review_turns_interval: 0,
        turn_id,
        actor: "claude-1",
        build_id: None,
        runner: "claude",
        model: None,
        transcript_path: "runs/c.log",
        supervisor_holder: GUARD,
        lease_holder: Some("supervisor:abc"),
        resumed_from_turn_id: None,
        runner_session_id: None,
        session_source: None,
        prompt_delivery: None,
        claimed_wake_ids: wakes,
        specialist: None,
        resume: None,
    };
    f.board
        .launch_turn_captured_with_role_limit(&spec, Some(20))
        .unwrap()
        .map(|l| l.turn)
}

#[test]
fn launch_of_an_archived_chat_agent_is_refused_and_retires_its_unowned_wakes() {
    let mut f = fixture();
    f.board.create_chat_agent("claude", None).unwrap();
    f.board
        .post_message("dm-claude-1", None, "user", "hi", &[])
        .unwrap();
    let claimed = f.board.claim_wakes_for_target("claude-1").unwrap();
    let ids: Vec<i64> = claimed.iter().map(|w| w.id).collect();
    f.board
        .enqueue_wake("claude-1", "timer", Some("general"), None)
        .unwrap();
    // The user archives after the claim but before the launch tx (it drops pending wakes only).
    f.board.archive_dm("claude-1").unwrap();
    assert!(
        f.board
            .enqueue_wake("claude-1", "timer", Some("general"), None)
            .is_err()
    );
    // Simulate a stray unclaimed row left by a pre-upgrade client.
    f.board.conn().execute("INSERT INTO wakes(target,reason,channel_id,status,created_at) VALUES('claude-1','timer','general','pending','a')",[]).unwrap();
    assert_eq!(
        launch_chat(&mut f, "t_chat", &ids).unwrap_err(),
        LaunchRefusal::ChatArchived
    );
    let open: i64 = f
        .board
        .conn()
        .query_row("SELECT COUNT(*) FROM turn_runs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(open, 0);
    let active: i64 = f
        .board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE target = 'claude-1' AND status <> 'done'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(active, 0);
    // An open chat launches normally (Board-level unarchive only to exercise the check).
    f.board.unarchive_dm("claude-1").unwrap();
    f.board
        .conn()
        .execute(
            "UPDATE instances SET lifecycle='active' WHERE id='claude-1'",
            [],
        )
        .unwrap();
    assert_eq!(
        launch_chat(&mut f, "t_chat", &[]).unwrap().actor,
        "claude-1"
    );
}

#[test]
fn startup_repair_completes_wakes_of_a_chat_archived_turn_and_requeues_a_shutdown_one() {
    let mut f = fixture();
    f.board.create_chat_agent("claude", None).unwrap();
    for (turn, cause) in [("t_arch", "chat-archived"), ("t_shut", "shutdown")] {
        f.board
            .conn()
            .execute(
                "INSERT INTO turn_runs (id, actor, runner, started_at, ended_at, outcome, outcome_cause)
                 VALUES (?1, 'claude-1', 'claude', ?2, ?2, 'interrupted', ?3)",
                params![turn, now_rfc3339(), cause],
            )
            .unwrap();
        let w = f
            .board
            .enqueue_wake("claude-1", "user_message", None, None)
            .unwrap();
        f.board
            .conn()
            .execute(
                "UPDATE wakes SET status = 'running', claimed_by_turn_id = ?2 WHERE id = ?1",
                params![w.id, turn],
            )
            .unwrap();
    }
    assert_eq!(f.board.repair_running_wakes(GUARD).unwrap(), (1, 1));
    let states: Vec<(Option<String>, String)> = f
        .board
        .conn()
        .prepare("SELECT claimed_by_turn_id, status FROM wakes ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        states,
        [
            (Some("t_arch".to_string()), "done".to_string()),
            (None, "pending".to_string())
        ]
    );
}

#[test]
fn chat_agent_failure_posts_a_notice_in_its_chat_and_nothing_in_escalations() {
    let mut f = fixture();
    f.board.create_chat_agent("claude", None).unwrap();
    f.board
        .post_message("dm-claude-1", None, "user", "hi", &[])
        .unwrap();
    let claimed: Vec<i64> = claim(&mut f.board, "claude-1");
    launch_chat(&mut f, "t_chat", &claimed).unwrap();
    let escalations_before = f.board.latest_message_id("escalations").unwrap();
    let CompletionResult::Completed(_) = complete(&mut f, "t_chat", TurnOutcome::Failed, None)
    else {
        panic!()
    };
    let msgs = f
        .board
        .read_recent_messages(Some("dm-claude-1"), None, 10)
        .unwrap();
    let notice = msgs.iter().find(|m| m.author == "system").unwrap();
    assert!(
        notice.body.starts_with("Turn `t_chat` failed ("),
        "{}",
        notice.body
    );
    assert!(
        notice.body.ends_with("Send another message to retry."),
        "{}",
        notice.body
    );
    assert_eq!(
        f.board.latest_message_id("escalations").unwrap(),
        escalations_before
    );
    assert!(f.board.list_pending_wakes(None).unwrap().is_empty());
}

#[test]
fn chat_archived_interruption_completes_its_wakes_without_requeue() {
    let mut f = fixture();
    f.board.create_chat_agent("claude", None).unwrap();
    f.board
        .post_message("dm-claude-1", None, "user", "hi", &[])
        .unwrap();
    let claimed: Vec<i64> = claim(&mut f.board, "claude-1");
    launch_chat(&mut f, "t_chat", &claimed).unwrap();
    f.board.archive_dm("claude-1").unwrap();
    let CompletionResult::Completed(s) = complete(
        &mut f,
        "t_chat",
        TurnOutcome::Interrupted,
        Some(OutcomeCause::ChatArchived),
    ) else {
        panic!()
    };
    assert_eq!(s.wakes_requeued, 0);
    let active: i64 = f
        .board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE status <> 'done'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(active, 0);
    // No notice for an archived chat or an interruption.
    assert!(
        f.board
            .read_recent_messages(Some("dm-claude-1"), None, 10)
            .unwrap()
            .iter()
            .all(|m| m.author != "system")
    );
}

/// ADR 028: a specialist finishing in a legacy-named build channel posts and wakes there.
#[test]
fn specialist_completion_uses_the_legacy_build_channel() {
    let mut f = fixture();
    let legacy = crate::board::rename_build_channel_to_legacy(f.board.conn(), &f.build_id).unwrap();
    let job = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "work", true, false)
        .unwrap();
    launch_job(&mut f, &job, "t_legacy", None);
    let CompletionResult::Completed(_) = complete(&mut f, "t_legacy", TurnOutcome::Succeeded, None)
    else {
        panic!()
    };
    let (channel, message): (Option<String>, Option<i64>) = f
        .board
        .conn()
        .query_row(
            "SELECT channel_id, message_id FROM wakes WHERE reason = 'specialist_done'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(channel.as_deref(), Some(legacy.as_str()));
    let fallback = f.board.get_message(message.unwrap()).unwrap().unwrap();
    assert_eq!(fallback.channel_id, legacy);
    assert!(fallback.body.contains("completed"), "{}", fallback.body);
}

/// ADR 028: completion never wedges on a missing build channel row. The job finishes and the
/// Lead still gets its `specialist_done` wake, with no channel or message.
#[test]
fn specialist_completion_without_a_build_channel_still_wakes_the_lead() {
    let mut f = fixture();
    let job = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "work", true, false)
        .unwrap();
    launch_job(&mut f, &job, "t_nochan", None);
    f.board
        .conn()
        .execute("DELETE FROM channels WHERE id = 'alpha'", [])
        .unwrap();
    let CompletionResult::Completed(summary) =
        complete(&mut f, "t_nochan", TurnOutcome::Succeeded, None)
    else {
        panic!()
    };
    assert_eq!(summary.job_status.as_deref(), Some("completed"));
    assert!(summary.specialist_done);
    let (target, channel, message): (String, Option<String>, Option<i64>) = f
        .board
        .conn()
        .query_row(
            "SELECT target, channel_id, message_id FROM wakes WHERE reason = 'specialist_done'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(target, "lead:alpha");
    assert_eq!(channel, None);
    assert_eq!(message, None);
}

/// ADR 028: the assume-dead audit for a build with no channel row goes to `#escalations` only.
#[test]
fn reconcile_audit_without_a_build_channel_posts_only_to_escalations() {
    let mut f = fixture();
    held_lead(&mut f, "t_audit");
    f.board
        .conn()
        .execute("DELETE FROM channels WHERE id = 'alpha'", [])
        .unwrap();
    let (_, reqs) = f
        .board
        .insert_reconcile_requests(&["t_audit".to_string()], "user", "box rebooted")
        .unwrap();
    let res = f
        .board
        .apply_assume_dead(&reqs[0].id, &[], None, GUARD)
        .unwrap();
    assert!(matches!(res, ApplyResult::Applied(_)), "{res:?}");
    let audit_channels: Vec<String> = f
        .board
        .conn()
        .prepare(
            "SELECT channel_id FROM messages WHERE body LIKE '%reconciled held orphaned turn%' ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(audit_channels, vec!["escalations".to_string()]);
}

#[test]
fn legacy_repair_skips_finished_build_lead() {
    let mut f = fixture();
    let job = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "legacy", false, true)
        .unwrap();
    assert!(f.board.mark_specialist_running(&job.id).unwrap());
    f.board
        .conn()
        .execute(
            "UPDATE builds SET status='aborted' WHERE id=?",
            [&f.build_id],
        )
        .unwrap();
    let RepairResult::Repaired(summary) = f
        .board
        .repair_job_for_ended_turn(&job.id, None, GUARD)
        .unwrap()
    else {
        panic!()
    };
    assert!(!summary.specialist_done);
    assert_eq!(specialist_done_count(&f.board), 0);
}

#[test]
fn sibling_report_cannot_mask_fallback_or_supply_a_session() {
    let mut f = fixture();
    let mut job = || {
        f.board
            .enqueue_specialist_job(&f.build_id, "coder", None, "work", false, true)
            .unwrap()
    };
    let a = job();
    let b = job();
    let c = job();
    launch_job_resuming(&mut f, &a, "a", "absent");
    launch_job_resuming(&mut f, &b, "b", "absent");
    f.board
        .post_message_with_options(
            "alpha",
            None,
            "coder:alpha",
            "report",
            &[],
            PostOptions {
                author_turn: Some("a"),
                ..Default::default()
            },
        )
        .unwrap();
    complete(&mut f, "b", TurnOutcome::Succeeded, None);
    let msgs = f
        .board
        .read_messages(Some("alpha"), None, None, 100)
        .unwrap();
    assert!(
        msgs.iter()
            .any(|m| m.author == "system" && m.body.contains(&b.id))
    );
    f.board
        .conn()
        .execute(
            "UPDATE turn_runs SET runner_session_id='sess-b' WHERE id='b'",
            [],
        )
        .unwrap();
    let fresh = launch_job_resuming(&mut f, &c, "c", "b");
    assert_eq!(fresh.resumed_from_turn_id, None);
}

#[test]
fn alias_lease_backout_and_finished_turn_lookup_use_owner() {
    let mut f = fixture();
    f.board.seed_reactive("ops");
    f.board.add_instance_alias("ops", "ops:w").unwrap();
    let tx = f.board.write_tx().unwrap();
    assert!(acquire_lease_tx(&tx, "turn:ops:w", "holder", 60).unwrap());
    assert!(!acquire_lease_tx(&tx, "turn:ops", "other", 60).unwrap());
    tx.commit().unwrap();
    f.board
        .requeue_wakes_and_release_lease(&[], "turn:ops:w", "holder")
        .unwrap();
    assert!(f.board.get_active_lease("turn:ops").unwrap().is_none());
    f.board.conn().execute("INSERT INTO turn_runs(id,actor,runner,started_at,ended_at) VALUES('past','ops','claude','a','b')",[]).unwrap();
    assert_eq!(
        f.board
            .latest_finished_turn_for_actor("ops:w")
            .unwrap()
            .unwrap()
            .id,
        "past"
    );
}

#[test]
fn physical_writer_survives_expiry_replacement_and_hold() -> Result<()> {
    let (dir, mut board) = temp_board();
    let path = dir.path().join("target");
    std::fs::create_dir(&path)?;
    let build = board.create_build(
        "alpha",
        None,
        "main",
        "ab/alpha",
        path.to_str().unwrap(),
        None,
        2,
    )?;
    board.take_over_supervisor_lease(None, "sup|me", 60)?;
    let mut f = Fixture {
        _dir: dir,
        board,
        build_id: build.id,
    };
    let job = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "one", true, false)?;
    let other = f
        .board
        .enqueue_specialist_job(&f.build_id, "coder", None, "two", true, true)?;
    let key = f.board.job_target(&job.id)?.resource.unwrap();
    launch_job(&mut f, &job, "first", None);
    f.board.conn().execute(
        "UPDATE leases SET expires_at='2000' WHERE holder=?",
        [&job.id],
    )?;
    assert!(!f.board.acquire_lease(&key, "foreign", 60)?);
    let launch = |f: &mut Fixture, contender: &SpecialistJob, actor: &str| {
        f.board.launch_turn(&LaunchSpec {
            capture: None,
            review_turns_interval: 0,
            turn_id: "second",
            actor,
            build_id: Some(&contender.build_id),
            runner: "claude",
            model: None,
            transcript_path: "test",
            supervisor_holder: GUARD,
            lease_holder: None,
            resumed_from_turn_id: None,
            runner_session_id: None,
            session_source: None,
            prompt_delivery: None,
            claimed_wake_ids: &[],
            specialist: Some(SpecialistLaunch {
                job_id: &contender.id,
                write_lease: None,
            }),
            resume: None,
        })
    };
    let attempt = |f: &mut Fixture| launch(f, &other, "coder:alpha");
    assert!(matches!(
        attempt(&mut f)?,
        Err(LaunchRefusal::WriteLeaseBusy)
    ));
    std::fs::rename(&path, path.with_extension("original"))?;
    std::fs::create_dir(&path)?;
    // A move changes the registered path without changing the Unix resource.
    // The second Build has neither alpha's slug lease nor its Build hold.
    #[cfg(unix)]
    let beta = {
        let moved = path.with_extension("original");
        let build = f.board.create_build(
            "beta",
            None,
            "main",
            "ab/beta",
            moved.to_str().unwrap(),
            None,
            2,
        )?;
        let contender = f
            .board
            .enqueue_specialist_job(&build.id, "coder", None, "peer", true, false)?;
        assert_eq!(
            f.board.job_target(&contender.id)?.resource.as_ref(),
            Some(&key)
        );
        assert!(matches!(
            launch(&mut f, &contender, "coder:beta")?,
            Err(LaunchRefusal::WriteLeaseBusy)
        ));
        contender
    };
    f.board.place_hold("first", "unknown", GUARD)?;
    assert_eq!(
        f.board.get_active_lease(&key)?.unwrap().holder,
        "orphan-hold:first"
    );
    assert!(matches!(attempt(&mut f)?, Err(LaunchRefusal::Held(_))));
    #[cfg(unix)]
    assert!(matches!(
        launch(&mut f, &beta, "coder:beta")?,
        Err(LaunchRefusal::WriteLeaseBusy)
    ));
    complete(&mut f, "first", TurnOutcome::Succeeded, None);
    assert!(f.board.get_active_lease(&key)?.is_none());
    assert!(matches!(
        attempt(&mut f)?,
        Err(LaunchRefusal::TargetUnavailable)
    ));
    assert_eq!(f.board.get_build_by_slug("alpha")?.unwrap().turns_used, 1);
    std::fs::remove_dir(&path)?;
    std::fs::rename(path.with_extension("original"), &path)?;
    attempt(&mut f)?.unwrap();
    f.board.release_lease(&key, Some(&job.id))?;
    assert_eq!(f.board.get_active_lease(&key)?.unwrap().holder, other.id);
    Ok(())
}
