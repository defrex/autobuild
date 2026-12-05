use rusqlite::params;
use tempfile::TempDir;

use super::*;

fn msg(id: i64, body: &str) -> Message {
    Message {
        id,
        channel_id: "build-x".into(),
        thread_id: None,
        author: "coder:x".into(),
        body: body.into(),
        mentions: vec![],
        attachments: vec![],
        created_at: "2026-12-05T00:00:00Z".into(),
    }
}

fn ctx() -> ResumeContext {
    ResumeContext {
        runner: "sh+resume:true".into(),
        model: None,
        adapter_supports_resume: true,
        workdir_exists: true,
        resume_interrupted: true,
        max_resume_chain: 3,
    }
}

#[allow(clippy::too_many_arguments)]
fn insert_turn(
    b: &Board,
    id: &str,
    started: &str,
    outcome: Option<&str>,
    cause: Option<&str>,
    session: Option<&str>,
    delivery: Option<&str>,
    resumed_from: Option<&str>,
) {
    b.conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, runner, started_at, ended_at, outcome, outcome_cause,
                                   runner_session_id, prompt_delivery, resumed_from_turn_id)
             VALUES (?1, 'lead:x', 'sh+resume:true', ?2, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![id, started, outcome, cause, session, delivery, resumed_from],
        )
        .unwrap();
}

const DELIVERY: &str = r#"{"v":1,"channels":[{"channel":"build-x","through":7}],"cross":[3]}"#;

#[test]
fn delta_since_respects_ack_and_previous_through() {
    let mut prev = PromptDelivery::new();
    prev.set_through("build-x", 10);
    assert_eq!(delta_since(4, &prev, "build-x"), 10);
    assert_eq!(
        delta_since(12, &prev, "build-x"),
        12,
        "an ab inbox --ack moved the cursor"
    );
    assert_eq!(delta_since(4, &prev, "general"), 4);
}

#[test]
fn coordinator_plan_resumes_latest_interrupted_turn_only() {
    let tmp = TempDir::new().unwrap();
    let b = Board::open_and_init(&tmp.path().join("b.db")).unwrap();
    assert!(matches!(
        coordinator_resume_plan(&b, "lead:x", &ctx()).unwrap(),
        Err(Ineligible::Outcome(None))
    ));

    insert_turn(
        &b,
        "t1",
        "2026-12-05T00:00:01Z",
        Some("interrupted"),
        Some("shutdown"),
        Some("S1"),
        Some(DELIVERY),
        None,
    );
    let plan = coordinator_resume_plan(&b, "lead:x", &ctx())
        .unwrap()
        .unwrap();
    assert_eq!(
        plan.mode,
        LaunchMode::Resume {
            session_id: "S1".into(),
            from_turn_id: "t1".into()
        }
    );
    assert_eq!(plan.prev_delivery.through("build-x"), Some(7));

    // A later succeeded turn supersedes it (D2-like: only the latest is a candidate).
    insert_turn(
        &b,
        "t2",
        "2026-12-05T00:00:02Z",
        Some("succeeded"),
        None,
        Some("S2"),
        Some(DELIVERY),
        None,
    );
    assert!(matches!(
        coordinator_resume_plan(&b, "lead:x", &ctx()).unwrap(),
        Err(Ineligible::Outcome(Some(_)))
    ));
}

#[test]
fn coordinator_plan_rejects_legacy_delivery_and_chain_cap() {
    let tmp = TempDir::new().unwrap();
    let b = Board::open_and_init(&tmp.path().join("b.db")).unwrap();
    insert_turn(
        &b,
        "t1",
        "2026-12-05T00:00:01Z",
        Some("interrupted"),
        Some("shutdown"),
        Some("S"),
        None,
        None,
    );
    assert!(matches!(
        coordinator_resume_plan(&b, "lead:x", &ctx()).unwrap(),
        Err(Ineligible::NoDelivery)
    ));
    insert_turn(
        &b,
        "t2",
        "2026-12-05T00:00:02Z",
        Some("interrupted"),
        Some("shutdown"),
        Some("S"),
        Some(DELIVERY),
        Some("t1"),
    );
    insert_turn(
        &b,
        "t3",
        "2026-12-05T00:00:03Z",
        Some("timed_out"),
        Some("timeout"),
        Some("S"),
        Some(DELIVERY),
        Some("t2"),
    );
    let mut c = ctx();
    c.max_resume_chain = 2;
    assert!(matches!(
        coordinator_resume_plan(&b, "lead:x", &c).unwrap(),
        Err(Ineligible::ChainCap { cap: 2 })
    ));
    c.max_resume_chain = 3;
    assert!(coordinator_resume_plan(&b, "lead:x", &c).unwrap().is_ok());
    c.resume_interrupted = false;
    assert!(matches!(
        coordinator_resume_plan(&b, "lead:x", &c).unwrap(),
        Err(Ineligible::Disabled)
    ));
}

#[test]
fn continuation_prompt_has_notice_assignment_delta_and_cross() {
    let deltas = vec![ChannelDelta {
        channel: "build-x".into(),
        messages: vec![msg(8, "hello"), msg(9, "world")],
        more_unread: 5,
    }];
    let cross = vec![msg(2, "old mention")];
    let p = compose_continuation_prompt(&ContinuationInput {
        prev_turn_id: "trn_old",
        cause: Some("shutdown"),
        ended_at: Some("2026-12-05T00:00:00Z"),
        new_turn_id: "trn_new",
        updated_assignment: Some("do the thing"),
        deltas: &deltas,
        cross_new: &cross,
        cross_already_delivered: &[3],
    });
    assert!(p.contains("`trn_old` was interrupted (shutdown)"));
    assert!(p.contains("AB_TURN_ID=trn_new"));
    assert!(p.contains("git status"));
    assert!(p.contains("## Updated Assignment\n\ndo the thing"));
    assert!(p.contains("[#8]") && p.contains("[#9]"));
    assert!(p.contains("5 more unread after #9"));
    assert!(p.contains("[#2] `coder:x`: old mention"));
    assert!(p.contains("Already delivered earlier in this session: #3"));
}

#[test]
fn continuation_prompt_bounds_delta_and_names_omitted_range() {
    let big = "x".repeat(20 * 1024);
    let deltas = vec![ChannelDelta {
        channel: "build-x".into(),
        messages: vec![msg(1, &big), msg(2, &big), msg(3, "tail")],
        more_unread: 0,
    }];
    let p = compose_continuation_prompt(&ContinuationInput {
        prev_turn_id: "a",
        cause: None,
        ended_at: None,
        new_turn_id: "b",
        updated_assignment: None,
        deltas: &deltas,
        cross_new: &[],
        cross_already_delivered: &[],
    });
    assert!(p.contains("[#1]"));
    assert!(p.contains("messages #2–#3 omitted for size"));
    assert!(p.len() < CONTINUATION_DELTA_MAX_BYTES + 2048);

    let empty = compose_continuation_prompt(&ContinuationInput {
        deltas: &[],
        ..ContinuationInput {
            prev_turn_id: "a",
            cause: None,
            ended_at: None,
            new_turn_id: "b",
            updated_assignment: None,
            deltas: &[],
            cross_new: &[],
            cross_already_delivered: &[],
        }
    });
    assert!(empty.contains("No new Board messages"));
}
