//! Deterministic interleavings at the claim, launch and settlement boundaries.
use super::*;
use crate::board::{assignments::Request, lifecycle::ApplyResult};
use crate::context::RuntimeContext;

const ACTOR: &str = "helper:audit";
const OWNER: &str = "sup|owner";
const GUARD: Option<&str> = Some(OWNER);

fn fixture() -> (tempfile::TempDir, RuntimeContext, Board, Vec<i64>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile.toml");
    fs::write(
        &path,
        r#"profile_version=1
state_dir="state"
[inline]
role_version=1
[inline.roles.helper]
runner="claude"
kind="reactive"
assignment_only=true
instantiable=true
max_turns_per_hour=1
prompt="Inspect"
"#,
    )
    .unwrap();
    let ctx = RuntimeContext::profile(&path).unwrap();
    let mut board = Board::open_and_init(&ctx.identity.db()).unwrap();
    board.take_over_supervisor_lease(None, OWNER, 30).unwrap();
    let home = dir.path().join("home");
    fs::create_dir(&home).unwrap();
    board
        .assign(
            ctx.current(),
            "user",
            Request {
                role: "helper",
                dir: &home,
                name: Some("audit"),
                prompt: "Check",
                channel: "general",
                thread: None,
            },
        )
        .unwrap();
    // Model a live requester so both forms of completion delivery are observable.
    board
        .conn()
        .execute(
            "UPDATE assignments SET requester_instance_id='director', requester='director'",
            [],
        )
        .unwrap();
    let wakes = claim(&mut board);
    (dir, ctx, board, wakes)
}

fn claim(board: &mut Board) -> Vec<i64> {
    let wakes = board.claim_wakes_for_target(ACTOR).unwrap();
    assert_eq!(wakes.len(), 1);
    vec![wakes[0].id]
}

fn spec<'a>(turn_id: &'a str, wakes: &'a [i64]) -> LaunchSpec<'a> {
    LaunchSpec {
        capture: None,
        review_turns_interval: 0,
        turn_id,
        actor: ACTOR,
        build_id: None,
        runner: "claude",
        model: None,
        transcript_path: "runs/helper.log",
        supervisor_holder: GUARD,
        lease_holder: Some("supervisor:abc"),
        resumed_from_turn_id: None,
        runner_session_id: Some(turn_id),
        session_source: Some(SessionSource::Preassigned),
        prompt_delivery: None,
        claimed_wake_ids: wakes,
        specialist: None,
        resume: None,
    }
}

fn count(board: &Board, sql: &str) -> i64 {
    board.conn().query_row(sql, [], |row| row.get(0)).unwrap()
}

#[test]
fn pre_exec_home_drift_restores_fresh_under_cap_one() {
    let (dir, ctx, mut board, wakes) = fixture();
    let home = dir.path().join("home").canonicalize().unwrap();
    let saved = dir.path().join("saved");
    board
        .launch_turn_captured_with_role_limit(&spec("first", &wakes), Some(1))
        .unwrap()
        .unwrap();
    crate::board::assignments::check_turn(board.conn(), ACTOR, "helper", "first", &home).unwrap();
    fs::rename(&home, &saved).unwrap();
    let req = TurnRequest {
        actor: ACTOR.into(),
        role: "helper".into(),
        turn_id: "first".into(),
        build_slug: None,
        build_branch: None,
        target_branch: None,
        workdir: home.clone(),
        repo_root: dir.path().into(),
        prompt: "Check".into(),
        runner: ResolvedRoleRunner {
            runner: "claude".into(),
            model: None,
            args: vec![],
        },
        timeout_seconds: 3,
        override_scope: None,
        process_registry: None,
    };
    let ctl = TurnControl {
        child: Some(ctx.identity.child(home.clone(), None)),
        pinned_db: Some(ctx.identity.db()),
        mode: LaunchMode::Fresh {
            preassigned_session_id: Some("first".into()),
        },
        ..Default::default()
    };
    let result = run_headless_turn_with(&req, &ctl);
    let input = completion_input("first", result, GUARD.map(str::to_owned), None, None);
    assert_eq!(
        input.classified.cause,
        Some(OutcomeCause::HomeUnavailable),
        "{:?}",
        input.error
    );
    board.complete_turn(&input).unwrap();
    let turn = board.get_turn_run("first").unwrap().unwrap();
    assert!(turn.runner_session_id.is_none());
    assert!(turn.session_source.is_none());
    assert_eq!(
        count(
            &board,
            "SELECT count(*) FROM assignments WHERE completed_at IS NULL"
        ),
        1
    );
    board.refresh_homes().unwrap();
    fs::rename(saved, &home).unwrap();
    board.refresh_homes().unwrap();
    let retry = claim(&mut board);
    assert_eq!(retry, wakes);
    let launched = board
        .launch_turn_captured_with_role_limit(&spec("second", &retry), Some(1))
        .unwrap()
        .unwrap();
    assert_eq!(launched.turn.runner_session_id.as_deref(), Some("second"));
    assert!(launched.turn.resumed_from_turn_id.is_none());
}

fn assert_cancelled_once(board: &Board) {
    assert_eq!(
        count(
            board,
            "SELECT count(*) FROM assignments WHERE result='cancelled' AND state='terminated'"
        ),
        1
    );
    assert_eq!(
        count(
            board,
            "SELECT count(*) FROM messages WHERE body='Assignment helper:audit: cancelled'"
        ),
        1
    );
    assert_eq!(
        count(
            board,
            "SELECT count(*) FROM wakes WHERE reason='assignment_done' AND target='director'"
        ),
        1
    );
    assert_eq!(
        count(
            board,
            "SELECT count(*) FROM wakes WHERE target='helper:audit' AND status!='done'"
        ),
        0
    );
}

#[test]
fn terminate_between_claim_and_launch_fences_worker_and_repair() {
    let (_dir, ctx, mut board, wakes) = fixture();
    board
        .terminate_assignment(ctx.current(), "user", ACTOR)
        .unwrap();
    assert!(
        board
            .launch_turn_captured_with_role_limit(&spec("late", &wakes), Some(1))
            .is_err()
    );
    assert!(board.get_turn_run("late").unwrap().is_none());
    assert_eq!(board.requeue_unstamped_wakes(&wakes).unwrap(), 0);
    board
        .conn()
        .execute(
            "UPDATE wakes SET status='running', processed_at=NULL WHERE reason='assignment'",
            [],
        )
        .unwrap();
    assert_eq!(board.repair_running_wakes(GUARD).unwrap(), (0, 1));
    assert_cancelled_once(&board);
}

#[test]
fn termination_wins_over_late_completion_and_held_orphan_reconciliation() {
    for held in [false, true] {
        let (_dir, ctx, mut board, wakes) = fixture();
        board
            .acquire_lease("turn:helper:audit", "supervisor:abc", 120)
            .unwrap();
        board
            .launch_turn_captured_with_role_limit(&spec("live", &wakes), Some(1))
            .unwrap()
            .unwrap();
        if held {
            assert!(
                board
                    .place_hold("live", "unverifiable pgid member", GUARD)
                    .unwrap()
            );
        }
        board
            .terminate_assignment(ctx.current(), "user", ACTOR)
            .unwrap();
        assert_eq!(board.terminating(GUARD).unwrap(), ["live"]);
        assert_eq!(board.repair_running_wakes(GUARD).unwrap(), (0, 0));
        assert_eq!(
            count(
                &board,
                "SELECT count(*) FROM assignments WHERE state='terminating' AND completed_at IS NULL"
            ),
            1
        );
        let late = successful_turn();
        if held {
            assert!(board.launch_hold(ACTOR, None).unwrap().is_some());
            let (_, requests) = board
                .insert_reconcile_requests(&["live".into()], "user", "confirmed dead")
                .unwrap();
            let result = board
                .apply_assume_dead(&requests[0].id, &["EACCES".into()], None, GUARD)
                .unwrap();
            assert!(matches!(result, ApplyResult::Applied(_)));
            assert!(board.launch_hold(ACTOR, None).unwrap().is_none());
        } else {
            assert!(matches!(
                board.complete_turn(&late).unwrap(),
                CompletionResult::Completed(_)
            ));
        }
        assert!(matches!(
            board.complete_turn(&late).unwrap(),
            CompletionResult::AlreadyFinalized
        ));
        let turn = board.get_turn_run("live").unwrap().unwrap();
        assert_eq!(turn.outcome_cause.as_deref(), Some("terminated"));
        assert_eq!(
            count(
                &board,
                "SELECT count(*) FROM assignments WHERE completion_turn='live' AND result='cancelled'"
            ),
            1
        );
        assert_eq!(
            count(
                &board,
                "SELECT count(*) FROM wakes WHERE reason='assignment' AND status='done'"
            ),
            1
        );
        board.terminating(Some("sup|stale")).unwrap();
        assert_eq!(
            count(
                &board,
                "SELECT count(*) FROM assignments WHERE state='terminating'"
            ),
            1
        );
        board.terminating(GUARD).unwrap();
        board.terminating(GUARD).unwrap();
        board.conn().execute("UPDATE wakes SET status='running',processed_at=NULL,claimed_by_turn_id='live' WHERE reason='assignment'",[]).unwrap();
        assert_eq!(board.repair_running_wakes(GUARD).unwrap(), (0, 1));
        assert_cancelled_once(&board);
    }
}

fn successful_turn() -> CompletionInput {
    CompletionInput {
        turn_id: "live".into(),
        classified: Classified::new(TurnOutcome::Succeeded, None, Some(0)),
        duration_ms: 10,
        transcript_path: None,
        usage: None,
        tail_excerpt: String::new(),
        primary_tail_excerpt: String::new(),
        error: None,
        supervisor_holder: Some(OWNER.into()),
        resume_ctx: None,
        note: None,
        coordinator_failure: None,
    }
}

#[test]
fn termination_after_success_preserves_the_original_result() {
    let (_dir, ctx, mut board, wakes) = fixture();
    board
        .launch_turn_captured_with_role_limit(&spec("live", &wakes), Some(1))
        .unwrap()
        .unwrap();
    board.complete_turn(&successful_turn()).unwrap();
    board
        .terminate_assignment(ctx.current(), "user", ACTOR)
        .unwrap();
    assert_eq!(
        count(
            &board,
            "SELECT count(*) FROM assignments WHERE result='succeeded' AND state='terminated'"
        ),
        1
    );
    assert_eq!(
        count(
            &board,
            "SELECT count(*) FROM wakes WHERE reason='assignment_done'"
        ),
        1
    );
    assert_eq!(
        count(
            &board,
            "SELECT count(*) FROM messages WHERE body LIKE 'Assignment helper:audit:%'"
        ),
        1
    );
}

#[test]
fn lead_rechecks_home_between_claim_and_spawn() -> Result<()> {
    let (dir, ctx, mut board, _) = fixture();
    let home = dir.path().join("planning");
    fs::create_dir(&home)?;
    let build = board.create_build_with_changes(
        crate::board::BuildCoordination {
            slug: "research",
            ticket_id: None,
            lead_home: &home,
            turns_budget: 5,
            owner: None,
            inherited: None,
        },
        &[],
    )?;
    let actor = "lead:research";
    board.post_message("research", None, "user", "@lead Investigate", &[])?;
    let wakes = board
        .claim_wakes_for_target(actor)?
        .into_iter()
        .map(|w| w.id)
        .collect::<Vec<_>>();
    assert_eq!(wakes.len(), 1);
    let launch = LaunchSpec {
        actor,
        build_id: Some(&build.id),
        ..spec("research-turn", &wakes)
    };
    board
        .launch_turn_captured_with_role_limit(&launch, None)?
        .unwrap();
    crate::board::assignments::check_build_turn(
        board.conn(),
        actor,
        "lead",
        launch.turn_id,
        &home,
        Some("research"),
        crate::board::specialists::Phase::Running,
    )?;
    fs::rename(&home, dir.path().join("old"))?;
    fs::create_dir(&home)?;
    let request = TurnRequest {
        actor: actor.into(),
        role: "lead".into(),
        turn_id: launch.turn_id.into(),
        build_slug: Some(build.slug),
        build_branch: None,
        target_branch: None,
        workdir: home.clone(),
        repo_root: dir.path().into(),
        prompt: "Check".into(),
        runner: ResolvedRoleRunner {
            runner: "sh:touch launched".into(),
            model: None,
            args: vec![],
        },
        timeout_seconds: 3,
        override_scope: None,
        process_registry: None,
    };
    let ctl = TurnControl {
        child: Some(ctx.identity.child(home.clone(), None)),
        pinned_db: Some(ctx.identity.db()),
        ..Default::default()
    };
    let result = run_headless_turn_with(&request, &ctl);
    let input = completion_input(launch.turn_id, result, GUARD.map(str::to_owned), None, None);
    assert_eq!(
        input.classified.cause,
        Some(OutcomeCause::HomeUnavailable),
        "{:?}",
        input.error
    );
    board.complete_turn(&input)?;
    assert!(!home.join("launched").exists());
    assert!(
        board
            .get_turn_run(launch.turn_id)?
            .unwrap()
            .runner_session_id
            .is_none()
    );
    assert_eq!(board.list_pending_wakes(Some(actor))?.len(), 1);
    Ok(())
}
