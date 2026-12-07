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
        elapsed_ms: Some(2_112_000),
        ended_at: Some("2026-12-05T00:00:00Z"),
        new_turn_id: "trn_new",
        updated_assignment: Some("do the thing"),
        deltas: &deltas,
        cross_new: &cross,
        cross_already_delivered: &[3],
    });
    assert!(
        p.contains(
            "`trn_old` was interrupted (shutdown) after 35m12s (ended 2026-12-05T00:00:00Z). This is a new turn"
        ),
        "{p}"
    );
    assert!(p.contains("AB_TURN_ID=trn_new"));
    assert!(p.contains("git status"));
    assert!(p.contains("## Updated Assignment\n\ndo the thing"));
    assert!(p.contains("[#8]") && p.contains("[#9]"));
    assert!(p.contains("5 more unread after #9"));
    assert!(p.contains("[#2] `coder:x`: old mention"));
    assert!(p.contains("Already delivered earlier in this session: #3"));
}

#[test]
fn continuation_prompt_marks_external_agent_authors() {
    let with_author = |id: i64, author: &str| Message {
        author: author.into(),
        ..msg(id, "hi")
    };
    assert_eq!(
        render_message(&with_author(4, "external:antigravity")),
        "[#4] `external:antigravity` [external agent]: hi\n"
    );
    assert_eq!(render_message(&with_author(4, "user")), "[#4] `user`: hi\n");
    let deltas = vec![ChannelDelta {
        channel: "build-x".into(),
        messages: vec![with_author(8, "external:claude"), with_author(9, "user")],
        more_unread: 0,
    }];
    let cross = vec![with_author(2, "external")];
    let p = compose_continuation_prompt(&ContinuationInput {
        prev_turn_id: "a",
        cause: None,
        elapsed_ms: None,
        ended_at: None,
        new_turn_id: "b",
        updated_assignment: None,
        deltas: &deltas,
        cross_new: &cross,
        cross_already_delivered: &[],
    });
    assert!(
        p.contains("[#8] `external:claude` [external agent]: hi"),
        "{p}"
    );
    assert!(p.contains("[#9] `user`: hi"), "{p}");
    assert!(!p.contains("`user` [external agent]"), "{p}");
    assert!(p.contains("[#2] `external` [external agent]: hi"), "{p}");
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
        elapsed_ms: None,
        ended_at: None,
        new_turn_id: "b",
        updated_assignment: None,
        deltas: &deltas,
        cross_new: &[],
        cross_already_delivered: &[],
    });
    assert!(p.contains("[#1]"));
    assert!(p.contains("`a` was interrupted. This is a new turn"), "{p}");
    assert!(!p.contains(" after ") && !p.contains("(ended "));
    assert!(p.contains("messages #2–#3 omitted for size"));
    assert!(p.len() < CONTINUATION_DELTA_MAX_BYTES + 2048);

    let empty = compose_continuation_prompt(&ContinuationInput {
        deltas: &[],
        ..ContinuationInput {
            prev_turn_id: "a",
            cause: None,
            elapsed_ms: None,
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

// --- delivery_* (plan §1): Board-backed cycles through the real launch/completion txs --------

mod delivery {
    use super::*;
    use crate::board::lifecycle::{
        Classified, CompletionInput, LaunchSpec, OutcomeCause, ResumeChoice, TurnOutcome,
    };

    const SUP: &str = "sup|me";

    fn board() -> (TempDir, Board) {
        let tmp = TempDir::new().unwrap();
        let mut b = Board::open_and_init(&tmp.path().join("b.db")).unwrap();
        b.create_build("x", None, "main", "ab/x", "/tmp/x", None, 1000)
            .unwrap();
        b.take_over_supervisor_lease(None, SUP, 3600).unwrap();
        (tmp, b)
    }

    fn post(b: &mut Board, ch: &str, n: usize) -> Vec<i64> {
        (0..n)
            .map(|i| {
                b.post_message(ch, None, "user", &format!("m{i}"), &[])
                    .unwrap()
                    .id
            })
            .collect()
    }

    /// One coordinator turn: reads every channel (fresh from the cursor, or the continuation
    /// delta after `prev`), launches through the tx, and completes with `outcome`.
    struct Turn {
        id: String,
        delivery: PromptDelivery,
        reads: Vec<ChannelRead>,
        cross_new: Vec<i64>,
        cross_already: Vec<i64>,
    }

    #[allow(clippy::too_many_arguments)]
    fn turn(
        b: &mut Board,
        actor: &str,
        channels: &[&str],
        prev: Option<&Turn>,
        wake_msgs: &[i64],
        outcome: TurnOutcome,
        cause: Option<OutcomeCause>,
        n: usize,
    ) -> Turn {
        let id = format!("t{n}");
        let mut delivery = prev.map_or_else(PromptDelivery::new, |p| p.delivery.clone());
        let mut reads = Vec::new();
        for ch in channels {
            let cur = b.get_cursor(actor, ch).unwrap();
            let since = prev.map_or(cur, |p| delta_since(cur, &p.delivery, ch));
            let r = read_channel(b, actor, ch, since).unwrap();
            delivery.set_through(ch, r.through);
            reads.push(r);
        }
        let (already, new): (Vec<i64>, Vec<i64>) = wake_msgs
            .iter()
            .partition(|id| prev.is_some_and(|p| p.delivery.cross.contains(id)));
        delivery.add_cross(new.iter().copied());
        let spec = LaunchSpec {
            capture: None,
            review_turns_interval: 0,
            turn_id: &id,
            actor,
            build_id: None,
            runner: "sh+resume:true",
            model: None,
            transcript_path: "runs/t.log",
            supervisor_holder: Some(SUP),
            lease_holder: Some("supervisor:l"),
            resumed_from_turn_id: None,
            runner_session_id: None,
            session_source: None,
            prompt_delivery: Some(&delivery),
            claimed_wake_ids: &[],
            specialist: None,
            resume: prev.map(|p| ResumeChoice {
                from_turn_id: &p.id,
                session_id: "S",
                delivery: &delivery,
                require_latest: true,
            }),
        };
        let launched = b.launch_turn(&spec).unwrap().unwrap();
        assert_eq!(
            launched.resumed_from_turn_id.as_deref(),
            prev.map(|p| p.id.as_str())
        );
        b.conn()
            .execute(
                "UPDATE turn_runs SET runner_session_id = 'S' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        let res = b
            .complete_turn(&CompletionInput {
                coordinator_failure: None,
                turn_id: id.clone(),
                classified: Classified::new(outcome, cause, Some(0)),
                duration_ms: 1,
                transcript_path: None,
                usage: None,
                tail_excerpt: String::new(),
                primary_tail_excerpt: String::new(),
                error: None,
                supervisor_holder: Some(SUP.into()),
                resume_ctx: None,
                note: None,
            })
            .unwrap();
        assert!(
            matches!(res, crate::board::lifecycle::CompletionResult::Completed(_)),
            "{res:?}"
        );
        Turn {
            id,
            delivery,
            reads,
            cross_new: new,
            cross_already: already,
        }
    }

    fn ids(r: &ChannelRead) -> Vec<i64> {
        r.delta.messages.iter().map(|m| m.id).collect()
    }

    fn interrupted() -> (TurnOutcome, Option<OutcomeCause>) {
        (TurnOutcome::Interrupted, Some(OutcomeCause::Shutdown))
    }

    #[test]
    fn delivery_more_than_100_messages_is_never_skipped() {
        for total in [150usize, 250] {
            let (_t, mut b) = board();
            let posted = post(&mut b, "build-x", total);
            let (o, c) = interrupted();
            let t1 = turn(&mut b, "lead:x", &["build-x"], None, &[], o, c, 1);
            assert_eq!(ids(&t1.reads[0]), posted[..100]);
            assert_eq!(t1.reads[0].delta.more_unread, total - 100);
            assert_eq!(
                b.get_cursor("lead:x", "build-x").unwrap(),
                0,
                "interrupted: no ack"
            );

            let t2 = turn(
                &mut b,
                "lead:x",
                &["build-x"],
                Some(&t1),
                &[],
                TurnOutcome::Succeeded,
                None,
                2,
            );
            let end = posted.len().min(200);
            assert_eq!(
                ids(&t2.reads[0]),
                posted[100..end],
                "delta starts after #100"
            );
            assert_eq!(t2.reads[0].delta.more_unread, total - end);
            // Ack equals the last delivered ID, never a high-water mark.
            assert_eq!(b.get_cursor("lead:x", "build-x").unwrap(), posted[end - 1]);

            let t3 = turn(
                &mut b,
                "lead:x",
                &["build-x"],
                None,
                &[],
                TurnOutcome::Succeeded,
                None,
                3,
            );
            assert_eq!(ids(&t3.reads[0]), posted[end..], "backlog never skipped");
        }
    }

    #[test]
    fn delivery_two_successive_interruptions_resume_from_cumulative_through() {
        let (_t, mut b) = board();
        let a = post(&mut b, "build-x", 3);
        let (o, c) = interrupted();
        let t1 = turn(&mut b, "lead:x", &["build-x"], None, &[], o, c, 1);
        let m = post(&mut b, "build-x", 2);
        let t2 = turn(&mut b, "lead:x", &["build-x"], Some(&t1), &[], o, c, 2);
        assert_eq!(ids(&t2.reads[0]), m);
        let z = post(&mut b, "build-x", 1);
        assert_eq!(b.get_cursor("lead:x", "build-x").unwrap(), 0);
        let t3 = turn(
            &mut b,
            "lead:x",
            &["build-x"],
            Some(&t2),
            &[],
            TurnOutcome::Succeeded,
            None,
            3,
        );
        assert_eq!(ids(&t3.reads[0]), z, "nothing re-presented as new");
        assert_eq!(t3.delivery.through("build-x"), Some(z[0]));
        assert_eq!(b.get_cursor("lead:x", "build-x").unwrap(), z[0]);
        assert!(a.iter().all(|id| *id < z[0]));
    }

    #[test]
    fn delivery_director_multi_channel_interleaving_and_external_cursors() {
        let (_t, mut b) = board();
        // External cursors of other actors must never move (the poster `user` advances its own
        // cursor on post, so it is excluded).
        b.set_cursor("lead:x", "general", 1).unwrap();
        b.set_cursor("lead:y", "merges", 1).unwrap();
        let snapshot = |b: &Board| -> Vec<(String, String, i64)> {
            let mut st = b
                .conn()
                .prepare(
                    "SELECT actor, channel_id, last_read_message_id FROM actor_cursors
                     WHERE actor NOT IN ('director', 'user') ORDER BY 1, 2",
                )
                .unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let before = snapshot(&b);
        let chans = ["general", "escalations", "merges"];
        let g1 = post(&mut b, "general", 2);
        let e1 = post(&mut b, "escalations", 1);
        let (o, c) = interrupted();
        let t1 = turn(&mut b, "director", &chans, None, &[], o, c, 1);
        let m1 = post(&mut b, "merges", 1);
        let g2 = post(&mut b, "general", 1);
        let t2 = turn(
            &mut b,
            "director",
            &chans,
            Some(&t1),
            &[],
            TurnOutcome::Succeeded,
            None,
            2,
        );
        assert_eq!(ids(&t1.reads[0]), g1);
        assert_eq!(ids(&t1.reads[1]), e1);
        assert_eq!(
            ids(&t2.reads[0]),
            g2,
            "general delta starts at its own through"
        );
        assert!(ids(&t2.reads[1]).is_empty());
        assert_eq!(ids(&t2.reads[2]), m1);
        assert_eq!(b.get_cursor("director", "general").unwrap(), g2[0]);
        assert_eq!(b.get_cursor("director", "escalations").unwrap(), e1[0]);
        assert_eq!(b.get_cursor("director", "merges").unwrap(), m1[0]);
        assert_eq!(
            snapshot(&b),
            before,
            "only the coordinator's own cursors move"
        );
    }

    #[test]
    fn delivery_old_cross_channel_message_woken_late_is_included() {
        let (_t, mut b) = board();
        let old = post(&mut b, "merges", 1)[0];
        let (o, c) = interrupted();
        let t1 = turn(&mut b, "lead:x", &["build-x"], None, &[], o, c, 1);
        // The old #merges mention's wake is claimed only after the interrupted launch.
        let t2 = turn(
            &mut b,
            "lead:x",
            &["build-x"],
            Some(&t1),
            &[old],
            TurnOutcome::Succeeded,
            None,
            2,
        );
        assert_eq!(t2.cross_new, vec![old], "included regardless of age");
        assert!(t2.delivery.cross.contains(&old));
        // A requeued wake already delivered is listed by ID only.
        let t3 = turn(&mut b, "lead:x", &["build-x"], None, &[], o, c, 3);
        let mut t3 = t3;
        t3.delivery.add_cross([old]);
        b.conn()
            .execute(
                "UPDATE turn_runs SET prompt_delivery = ?2 WHERE id = ?1",
                params![t3.id, t3.delivery.to_json()],
            )
            .unwrap();
        let t4 = turn(
            &mut b,
            "lead:x",
            &["build-x"],
            Some(&t3),
            &[old],
            TurnOutcome::Succeeded,
            None,
            4,
        );
        assert!(t4.cross_new.is_empty());
        assert_eq!(t4.cross_already, vec![old]);
    }

    #[test]
    fn delivery_randomized_interrupt_resume_cycles_lose_nothing() {
        // Deterministic LCG so failures reproduce.
        let mut seed: u64 = 0x5eed_1234;
        let mut rnd = |n: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        for _round in 0..5 {
            let (_t, mut b) = board();
            let mut all = Vec::new();
            let mut shown: Vec<i64> = Vec::new();
            let mut prev: Option<Turn> = None;
            let mut n = 0;
            for cycle in 0..4 {
                all.extend(post(&mut b, "build-x", rnd(130) as usize));
                n += 1;
                let last = cycle == 3;
                let (o, c) = if last {
                    (TurnOutcome::Succeeded, None)
                } else {
                    interrupted()
                };
                let t = turn(&mut b, "lead:x", &["build-x"], prev.as_ref(), &[], o, c, n);
                for r in &t.reads {
                    shown.extend(ids(r));
                }
                prev = Some(t);
            }
            let mut sorted = shown.clone();
            sorted.dedup();
            assert_eq!(sorted.len(), shown.len(), "nothing re-presented");
            let cursor = b.get_cursor("lead:x", "build-x").unwrap();
            // Everything up to the ack was shown, in order; the rest is still unread.
            let delivered: Vec<i64> = all.iter().copied().filter(|id| *id <= cursor).collect();
            assert_eq!(shown, delivered);
        }
    }

    /// (e) `max_resume_chain` through the real txs: repeated shutdown interruptions auto-resume
    /// up to the cap, then the next turn is fresh and the chain restarts (cap=2: fresh, r1, r2,
    /// fresh, r1). Cap 0 never resumes.
    #[test]
    fn chain_cap_resumes_up_to_the_cap_then_fresh() {
        for (cap, expected) in [
            (2u32, vec![false, true, true, false, true]),
            (0, vec![false, false, false]),
        ] {
            let (_t, mut b) = board();
            let mut c = ctx();
            c.max_resume_chain = cap;
            let mut prev: Option<Turn> = None;
            let mut got = Vec::new();
            for n in 0..expected.len() {
                let resumable = coordinator_resume_plan(&b, "lead:x", &c).unwrap().is_ok();
                let p = if resumable { prev.as_ref() } else { None };
                got.push(p.is_some());
                let (o, cause) = interrupted();
                let t = turn(&mut b, "lead:x", &["build-x"], p, &[], o, cause, n + 1);
                prev = Some(t);
            }
            assert_eq!(got, expected, "cap {cap}");
        }
    }
}

/// CP5 leftover: a specialist continuation delta is thread-scoped, bounded to 25 rows, and
/// reports the rows beyond the bound as `more_unread` (rendered as an "N more unread" notice).
#[test]
fn specialist_continuation_delta_reports_more_unread_in_its_thread() {
    let tmp = TempDir::new().unwrap();
    let mut b = Board::open_and_init(&tmp.path().join("b.db")).unwrap();
    b.create_build("x", None, "main", "ab/x", "/tmp/x", None, 1000)
        .unwrap();
    let root = b
        .post_message("build-x", None, "lead:x", "assignment", &[])
        .unwrap();
    let since = root.id;
    // 30 replies in the job's thread, 10 unrelated channel messages, 2 own posts.
    for i in 0..30 {
        b.post_message("build-x", Some(root.id), "lead:x", &format!("r{i}"), &[])
            .unwrap();
    }
    for i in 0..10 {
        b.post_message("build-x", None, "user", &format!("other{i}"), &[])
            .unwrap();
    }
    for i in 0..2 {
        b.post_message("build-x", Some(root.id), "coder:x", &format!("own{i}"), &[])
            .unwrap();
    }
    let d = read_specialist_delta(&b, "coder:x", "build-x", Some(root.id), since).unwrap();
    assert_eq!(d.messages.len(), 25);
    assert!(d.messages.iter().all(|m| m.thread_id == Some(root.id)));
    assert_eq!(
        d.more_unread,
        32 - 25,
        "5 thread replies + 2 own posts beyond the bound"
    );
    let prompt = compose_continuation_prompt(&ContinuationInput {
        prev_turn_id: "trn_a",
        cause: Some("timeout"),
        elapsed_ms: None,
        ended_at: None,
        new_turn_id: "trn_b",
        updated_assignment: None,
        deltas: std::slice::from_ref(&d),
        cross_new: &[],
        cross_already_delivered: &[],
    });
    let last = d.messages.last().unwrap().id;
    assert!(
        prompt.contains(&format!("(7 more unread after #{last}; run `ab inbox`)")),
        "{prompt}"
    );
    // Within the bound: nothing more unread.
    let tail_since = d.messages[20].id;
    let d = read_specialist_delta(&b, "coder:x", "build-x", Some(root.id), tail_since).unwrap();
    assert_eq!(d.more_unread, 0);
    // No thread: the channel-wide read and count.
    let d = read_specialist_delta(&b, "coder:x", "build-x", None, since).unwrap();
    assert_eq!(d.more_unread, 42 - 25);
}
