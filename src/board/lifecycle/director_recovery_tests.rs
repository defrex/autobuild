//! T-58: a recovered failed reactive Director turn runs the ADR 009 transition from the launch
//! facts persisted in `turn_runs.director_launch`; legacy rows keep the requeue.

use tempfile::TempDir;

use super::*;
use crate::board::failover::{DIRECTOR_COOLDOWN_TIMER_NOTE, DirectorLaunchFacts};
use crate::board::overrides::{NewRunnerOverride, rfc3339_plus_seconds};
use crate::runner_overrides::{DIRECTOR_FALLBACK_HOLD_LEASE, SYSTEM_SET_BY};

const GUARD: Option<&str> = Some("sup|me");
const LEASE: &str = "turn:director";
const HOLDER: &str = "supervisor:dir";
const COOLDOWN: u64 = 1800;

struct Env {
    _dir: TempDir,
    board: Board,
}

fn env() -> Env {
    let dir = TempDir::new().unwrap();
    let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
    board
        .take_over_supervisor_lease(None, "sup|me", 30)
        .unwrap();
    Env { _dir: dir, board }
}

fn primary_cfg() -> ResolvedRoleRunner {
    ResolvedRoleRunner {
        runner: "sh:primary".into(),
        model: None,
        args: vec![],
    }
}

fn fallback_cfg() -> DirectorFallbackConfig {
    DirectorFallbackConfig {
        runner: "sh:fallback".into(),
        model: Some("fb-model".into()),
        args: vec!["--fb".into()],
    }
}

struct Launch {
    wakes: Vec<i64>,
    through: i64,
}

/// Posts to `#general`, claims the Director wakes under the turn lease, and launches a reactive
/// Director turn the way dispatch does. `snapshot: None` launches without persisted facts.
fn launch_director(
    e: &mut Env,
    turn_id: &str,
    snapshot: Option<DirectorFallbackSnapshot<'_>>,
) -> Launch {
    e.board
        .post_message("general", None, "user", &format!("hi {turn_id}"), &[])
        .unwrap();
    let wakes: Vec<i64> = e
        .board
        .claim_wakes_for_target("director")
        .unwrap()
        .iter()
        .map(|w| w.id)
        .collect();
    assert!(!wakes.is_empty());
    assert!(e.board.acquire_lease(LEASE, HOLDER, 3600).unwrap());
    let through = e.board.latest_message_id("general").unwrap();
    let mut delivery = PromptDelivery::new();
    delivery.set_through("general", through);
    let cfg = primary_cfg();
    let expected = e
        .board
        .preview_effective_runner(&crate::runner_overrides::RunnerTarget::director(), &cfg)
        .unwrap()
        .runner;
    let spec = LaunchSpec {
        turn_id,
        actor: "director",
        build_id: None,
        runner: &cfg.runner,
        model: None,
        transcript_path: "runs/d.log",
        supervisor_holder: GUARD,
        lease_holder: Some(HOLDER),
        resumed_from_turn_id: None,
        runner_session_id: None,
        session_source: None,
        prompt_delivery: Some(&delivery),
        claimed_wake_ids: &wakes,
        specialist: None,
        resume: None,
        capture: Some(RunnerCapture {
            target: crate::runner_overrides::RunnerTarget::director(),
            config_runner: &cfg,
            expected: &expected,
            director_fallback: snapshot,
        }),
        review_turns_interval: 0,
    };
    e.board.launch_turn_captured(&spec).unwrap().unwrap();
    Launch { wakes, through }
}

fn with_fallback(fb: &DirectorFallbackConfig) -> Option<DirectorFallbackSnapshot<'_>> {
    Some(DirectorFallbackSnapshot {
        fallback: Some(fb),
        cooldown_seconds: COOLDOWN,
    })
}

/// Finalizes the turn as the recovery path does: footer outcome, no worker facts.
fn recover(
    e: &mut Env,
    turn_id: &str,
    outcome: TurnOutcome,
    cause: Option<OutcomeCause>,
    tail: &str,
    primary_tail: &str,
    now: &str,
) -> CompletionResult {
    e.board
        .complete_turn_at(
            &CompletionInput {
                coordinator_failure: None,
                turn_id: turn_id.into(),
                classified: Classified::new(outcome, cause, Some(3)),
                duration_ms: 1000,
                transcript_path: None,
                usage: None,
                tail_excerpt: tail.into(),
                primary_tail_excerpt: primary_tail.into(),
                error: None,
                supervisor_holder: GUARD.map(str::to_string),
                resume_ctx: None,
                note: None,
            },
            now,
        )
        .unwrap()
}

fn recover_failed(e: &mut Env, turn_id: &str, tail: &str, now: &str) -> CompletionSummary {
    match recover(e, turn_id, TurnOutcome::Failed, None, tail, "", now) {
        CompletionResult::Completed(s) => s,
        other => panic!("{other:?}"),
    }
}

fn count(board: &Board, sql: &str) -> i64 {
    board.conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

fn system_notices(board: &Board) -> Vec<String> {
    board
        .conn()
        .prepare(
            "SELECT body FROM messages WHERE channel_id = 'general' AND author = 'system' ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn wake_rows(board: &Board, ids: &[i64]) -> Vec<(String, Option<String>)> {
    ids.iter()
        .map(|id| {
            board
                .conn()
                .query_row(
                    "SELECT status, claimed_by_turn_id FROM wakes WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
        })
        .collect()
}

fn assert_requeued(board: &Board, ids: &[i64]) {
    for (status, owner) in wake_rows(board, ids) {
        assert_eq!(status, "pending");
        assert!(owner.is_none());
    }
}

fn assert_completed(board: &Board, ids: &[i64]) {
    for (status, _) in wake_rows(board, ids) {
        assert_eq!(status, "done");
    }
}

fn assert_lease_released(board: &Board) {
    assert!(board.get_active_lease(LEASE).unwrap().is_none());
}

fn now() -> String {
    Utc::now().to_rfc3339()
}

/// Counts of every side-effect row a Director failure transition may write.
fn side_effects(board: &Board) -> (i64, i64, i64, i64) {
    (
        count(board, "SELECT COUNT(*) FROM runner_overrides"),
        count(board, "SELECT COUNT(*) FROM timers"),
        count(
            board,
            &format!(
                "SELECT COUNT(*) FROM leases WHERE resource = '{DIRECTOR_FALLBACK_HOLD_LEASE}'"
            ),
        ),
        count(
            board,
            "SELECT COUNT(*) FROM messages WHERE channel_id = 'general' AND author = 'system'",
        ),
    )
}

#[test]
fn director_launch_persists_capture_and_fallback_snapshot() {
    let mut e = env();
    let fb = fallback_cfg();
    launch_director(&mut e, "trn_d", with_fallback(&fb));
    let t = e.board.get_turn_run("trn_d").unwrap().unwrap();
    let facts = DirectorLaunchFacts::parse(t.director_launch.as_deref().unwrap()).unwrap();
    assert_eq!(facts.runner, "sh:primary");
    assert_eq!(facts.selected_override, None);
    assert_eq!(facts.fallback.as_ref(), Some(&fb));
    assert_eq!(facts.cooldown_seconds, COOLDOWN);
    assert_eq!(
        facts.scope_rev,
        e.board
            .preview_effective_runner(
                &crate::runner_overrides::RunnerTarget::director(),
                &primary_cfg(),
            )
            .unwrap()
            .scope_rev
    );
    // The raw JSON never reaches service/UI snapshots.
    assert!(
        !serde_json::to_string(&t)
            .unwrap()
            .contains("director_launch")
    );

    // A Director capture without a snapshot, and an uncaptured launch, persist nothing.
    e.board
        .complete_turn(&CompletionInput {
            coordinator_failure: None,
            turn_id: "trn_d".into(),
            classified: Classified::new(TurnOutcome::Succeeded, None, Some(0)),
            duration_ms: 1,
            transcript_path: None,
            usage: None,
            tail_excerpt: String::new(),
            primary_tail_excerpt: String::new(),
            error: None,
            supervisor_holder: GUARD.map(str::to_string),
            resume_ctx: None,
            note: None,
        })
        .unwrap();
    launch_director(&mut e, "trn_none", None);
    let t = e.board.get_turn_run("trn_none").unwrap().unwrap();
    assert!(t.director_launch.is_none());
    let spec = LaunchSpec {
        turn_id: "trn_spec",
        actor: "coder:x",
        build_id: None,
        runner: "claude",
        model: None,
        transcript_path: "runs/s.log",
        supervisor_holder: GUARD,
        lease_holder: None,
        resumed_from_turn_id: None,
        runner_session_id: None,
        session_source: None,
        prompt_delivery: None,
        claimed_wake_ids: &[],
        specialist: None,
        resume: None,
        capture: None,
        review_turns_interval: 0,
    };
    e.board.launch_turn(&spec).unwrap().unwrap();
    let t = e.board.get_turn_run("trn_spec").unwrap().unwrap();
    assert!(t.director_launch.is_none());
}

#[test]
fn recovered_failed_director_with_facts_fails_over() {
    for outcome in [TurnOutcome::Failed, TurnOutcome::TimedOut] {
        let mut e = env();
        let fb = fallback_cfg();
        let l = launch_director(&mut e, "trn_d", with_fallback(&fb));
        let cursor_before = e.board.get_cursor("director", "general").unwrap();
        let CompletionResult::Completed(s) = recover(
            &mut e,
            "trn_d",
            outcome,
            (outcome == TurnOutcome::TimedOut).then_some(OutcomeCause::Timeout),
            "RECOVERED_TAIL",
            "",
            &now(),
        ) else {
            panic!()
        };
        assert_eq!(s.wakes_requeued, l.wakes.len(), "{outcome:?}");
        assert!(!s.cursors_acked);
        let o = e.board.get_runner_override("director").unwrap().unwrap();
        assert_eq!(o.set_by, SYSTEM_SET_BY);
        assert_eq!(o.runner, "sh:fallback");
        assert_eq!(o.model.as_deref(), Some("fb-model"));
        assert_eq!(o.source_turn_id.as_deref(), Some("trn_d"));
        assert!(o.is_pending());
        assert_eq!(o.pending_ttl_seconds, Some(COOLDOWN));
        assert_requeued(&e.board, &l.wakes);
        assert_eq!(
            e.board.get_cursor("director", "general").unwrap(),
            cursor_before
        );
        assert_ne!(cursor_before, l.through);
        let notices = system_notices(&e.board);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("failing over"), "{}", notices[0]);
        assert!(notices[0].contains("RECOVERED_TAIL"), "{}", notices[0]);
        if outcome == TurnOutcome::TimedOut {
            assert!(notices[0].contains("timed out (exit 3)"), "{}", notices[0]);
        } else {
            assert!(notices[0].contains("(exit 3)"), "{}", notices[0]);
        }
        assert_lease_released(&e.board);
        let t = e.board.get_turn_run("trn_d").unwrap().unwrap();
        assert_eq!(t.outcome.as_deref(), Some(outcome.as_str()));
    }
}

#[test]
fn recovered_failed_director_without_fallback_gives_up() {
    let mut e = env();
    let l = launch_director(
        &mut e,
        "trn_d",
        Some(DirectorFallbackSnapshot {
            fallback: None,
            cooldown_seconds: COOLDOWN,
        }),
    );
    // The footer's `ended` can be well in the past after an outage: the cooldown runs from it.
    let ended = (Utc::now() - ChronoDuration::hours(1)).to_rfc3339();
    let s = recover_failed(&mut e, "trn_d", "TAIL", &ended);
    assert_eq!(s.wakes_completed, l.wakes.len());
    assert_eq!(s.wakes_requeued, 0);
    assert_completed(&e.board, &l.wakes);
    let want = rfc3339_plus_seconds(
        DateTime::parse_from_rfc3339(&ended)
            .unwrap()
            .with_timezone(&Utc),
        COOLDOWN as i64,
    )
    .unwrap();
    let (fire_at, note): (String, String) = e
        .board
        .conn()
        .query_row(
            "SELECT fire_at, note FROM timers WHERE target = 'director'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(fire_at, want);
    assert_eq!(note, DIRECTOR_COOLDOWN_TIMER_NOTE);
    let hold: String = e
        .board
        .conn()
        .query_row(
            "SELECT expires_at FROM leases WHERE resource = ?1",
            params![DIRECTOR_FALLBACK_HOLD_LEASE],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hold, want);
    assert!(e.board.get_runner_override("director").unwrap().is_none());
    let notices = system_notices(&e.board);
    assert_eq!(notices.len(), 1);
    assert!(notices[0].starts_with("Director is down"), "{}", notices[0]);
    assert!(notices[0].contains("TAIL"));
    assert_lease_released(&e.board);
}

#[test]
fn recovered_failed_fallback_attempt_gives_up_with_primary_tail_or_reason() {
    for primary_tail in ["PRIMARY_TRANSCRIPT_TAIL", ""] {
        let mut e = env();
        let fb = fallback_cfg();
        launch_director(&mut e, "trn_primary", with_fallback(&fb));
        recover_failed(&mut e, "trn_primary", "PRIMARY_DOWN", &now());
        // The fallback attempt activates the pending row and persists it as its selection.
        let l = launch_director(&mut e, "trn_fb", with_fallback(&fb));
        let t = e.board.get_turn_run("trn_fb").unwrap().unwrap();
        let facts = DirectorLaunchFacts::parse(t.director_launch.as_deref().unwrap()).unwrap();
        assert!(facts.effective().is_director_fallback());
        assert_eq!(facts.runner, "sh:fallback");

        let ended = now();
        let CompletionResult::Completed(s) = recover(
            &mut e,
            "trn_fb",
            TurnOutcome::Failed,
            None,
            "FALLBACK_TAIL",
            primary_tail,
            &ended,
        ) else {
            panic!()
        };
        assert_eq!(s.wakes_completed, l.wakes.len());
        assert_completed(&e.board, &l.wakes);
        let want = rfc3339_plus_seconds(
            DateTime::parse_from_rfc3339(&ended)
                .unwrap()
                .with_timezone(&Utc),
            COOLDOWN as i64,
        )
        .unwrap();
        let o = e.board.get_runner_override("director").unwrap().unwrap();
        assert_eq!(o.set_by, SYSTEM_SET_BY);
        assert_eq!(o.expires_at.as_deref(), Some(want.as_str()));
        let notices = system_notices(&e.board);
        let last = notices.last().unwrap();
        assert!(
            last.contains(
                "The fallback failed after the primary Director failed (turn `trn_primary`)"
            ),
            "{last}"
        );
        assert!(last.contains("Fallback failure:"), "{last}");
        assert!(last.contains("FALLBACK_TAIL"), "{last}");
        if primary_tail.is_empty() {
            // No primary transcript: the launched-with override's reason stands in.
            assert!(
                last.contains("auto-failover: director turn trn_primary exit 3"),
                "{last}"
            );
        } else {
            assert!(last.contains("PRIMARY_TRANSCRIPT_TAIL"), "{last}");
        }
        assert_lease_released(&e.board);
    }
}

#[test]
fn recovered_failed_director_superseded_by_override_change() {
    let mut e = env();
    let fb = fallback_cfg();
    let l = launch_director(&mut e, "trn_d", with_fallback(&fb));
    e.board
        .set_runner_override(
            &NewRunnerOverride {
                scope: "director".into(),
                runner: "sh:human".into(),
                model: None,
                args: vec![],
                ttl_seconds: None,
                reason: String::new(),
            },
            "user",
        )
        .unwrap();
    let notices_before = system_notices(&e.board).len();
    let s = recover_failed(&mut e, "trn_d", "TAIL", &now());
    assert_eq!(s.wakes_requeued, l.wakes.len());
    assert_requeued(&e.board, &l.wakes);
    let o = e.board.get_runner_override("director").unwrap().unwrap();
    assert_eq!(o.set_by, "user");
    assert_eq!(count(&e.board, "SELECT COUNT(*) FROM timers"), 0);
    let notices = system_notices(&e.board);
    assert_eq!(notices.len(), notices_before + 1);
    assert!(notices.last().unwrap().contains("changed during the turn"));
    assert_lease_released(&e.board);
}

#[test]
fn recovered_failed_director_legacy_row_requeues_without_failover() {
    // NULL, malformed, unknown-version and corrupt-cooldown facts all behave as legacy rows.
    let fb = fallback_cfg();
    let unknown_version = {
        let mut v: serde_json::Value = serde_json::from_str(
            &DirectorLaunchFacts {
                v: 1,
                runner: "sh:primary".into(),
                model: None,
                args: vec![],
                selected_override: None,
                scope_rev: 0,
                fallback: Some(fb.clone()),
                cooldown_seconds: COOLDOWN,
            }
            .to_json(),
        )
        .unwrap();
        v["v"] = 2.into();
        v.to_string()
    };
    let huge_cooldown = format!(
        r#"{{"v":1,"runner":"sh:primary","model":null,"args":[],"selected_override":null,"scope_rev":0,"fallback":null,"cooldown_seconds":{}}}"#,
        u64::MAX
    );
    for facts in [
        None,
        Some("{bad".to_string()),
        Some(unknown_version),
        Some(huge_cooldown),
    ] {
        let mut e = env();
        let l = launch_director(&mut e, "trn_d", with_fallback(&fb));
        e.board
            .conn()
            .execute(
                "UPDATE turn_runs SET director_launch = ?1 WHERE id = 'trn_d'",
                params![facts],
            )
            .unwrap();
        let s = recover_failed(&mut e, "trn_d", "TAIL", &now());
        assert_eq!(s.wakes_requeued, l.wakes.len(), "{facts:?}");
        assert_eq!(s.wakes_completed, 0);
        assert!(!s.cursors_acked);
        assert_requeued(&e.board, &l.wakes);
        assert_eq!(side_effects(&e.board), (0, 0, 0, 0), "{facts:?}");
        assert_lease_released(&e.board);
    }
}

#[test]
fn recovered_resume_failure_and_interruption_bypass_failover_with_facts() {
    let fb = fallback_cfg();
    // Interrupted (orphaned/assumed dead): silent requeue.
    for (outcome, cause) in [
        (TurnOutcome::Interrupted, Some(OutcomeCause::Orphaned)),
        (TurnOutcome::Interrupted, Some(OutcomeCause::AssumedDead)),
    ] {
        let mut e = env();
        let l = launch_director(&mut e, "trn_d", with_fallback(&fb));
        let CompletionResult::Completed(s) =
            recover(&mut e, "trn_d", outcome, cause, "TAIL", "", &now())
        else {
            panic!()
        };
        assert_eq!(s.wakes_requeued, l.wakes.len());
        assert_requeued(&e.board, &l.wakes);
        assert_eq!(side_effects(&e.board), (0, 0, 0, 0), "{cause:?}");
    }

    // A failed resumed turn first gets one fresh retry, never failover.
    let mut e = env();
    launch_director(&mut e, "trn_prev", None);
    e.board
        .conn()
        .execute(
            "UPDATE turn_runs SET ended_at = started_at, outcome = 'interrupted' WHERE id = 'trn_prev'",
            [],
        )
        .unwrap();
    e.board
        .conn()
        .execute("DELETE FROM leases WHERE resource = ?1", params![LEASE])
        .unwrap();
    let l = launch_director(&mut e, "trn_d", with_fallback(&fb));
    e.board
        .conn()
        .execute(
            "UPDATE turn_runs SET resumed_from_turn_id = 'trn_prev' WHERE id = 'trn_d'",
            [],
        )
        .unwrap();
    let s = recover_failed(&mut e, "trn_d", "TAIL", &now());
    assert!(s.resume_failure);
    assert_requeued(&e.board, &l.wakes);
    assert_eq!(side_effects(&e.board), (0, 0, 0, 0));
}

#[test]
fn recovered_director_failover_is_idempotent() {
    let mut e = env();
    let fb = fallback_cfg();
    launch_director(&mut e, "trn_d", with_fallback(&fb));
    let ended = now();
    recover_failed(&mut e, "trn_d", "TAIL", &ended);
    let after = side_effects(&e.board);
    assert_eq!(after, (1, 0, 0, 1));
    assert_eq!(
        recover(
            &mut e,
            "trn_d",
            TurnOutcome::Failed,
            None,
            "TAIL",
            "",
            &ended
        ),
        CompletionResult::AlreadyFinalized
    );
    assert_eq!(side_effects(&e.board), after);
}
