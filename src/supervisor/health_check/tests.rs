use super::*;

fn now() -> DateTime<Utc> {
    parse_utc("2026-12-05T10:42:00Z").unwrap()
}

fn ticket(id: &str, priority: &str, created_at: &str, title: &str) -> Ticket {
    Ticket {
        id: id.into(),
        title: title.into(),
        body: String::new(),
        status: "ready".into(),
        target_branch: "main".into(),
        labels: vec![],
        priority: priority.into(),
        assignees: vec![],
        blocked_by: vec![],
        blockers_resolved: true,
        unresolved_blockers: vec![],
        kind: "work".into(),
        parent_id: None,
        external_url: None,
        source: "local".into(),
        created_at: created_at.into(),
        updated_at: created_at.into(),
    }
}

fn build(slug: &str, status: &str, signals: BuildHealthSignals) -> BuildHealth {
    BuildHealth {
        slug: slug.into(),
        ticket_id: Some(format!("T-{slug}")),
        status: status.into(),
        stage: "coding".into(),
        signals,
    }
}

fn snap(queue: Vec<Ticket>, builds: Vec<BuildHealth>, only_trigger: bool) -> HealthCheckSnapshot {
    HealthCheckSnapshot {
        capacity_used: builds.len(),
        capacity_total: 4,
        queue,
        builds,
        only_trigger,
        restart: None,
        upgrades: None,
    }
}

fn line_for<'a>(section: &'a str, slug: &str) -> &'a str {
    section
        .lines()
        .find(|l| l.starts_with(&format!("- `{slug}`")))
        .unwrap_or_else(|| panic!("no line for {slug} in:\n{section}"))
}

#[test]
fn capacity_line_queue_and_intro() {
    let s = snap(
        vec![
            ticket("T-9", "urgent", "2026-12-01T09:00:00+00:00", "Fix `it`"),
            ticket(
                "T-4",
                "normal",
                "2026-11-20T08:00:00Z",
                "Title\nwith @mention",
            ),
        ],
        vec![
            build("a", "active", BuildHealthSignals::default()),
            build("b", "active", BuildHealthSignals::default()),
        ],
        true,
    );
    let out = format_health_check_section(&s, now());
    assert!(out.starts_with("## Health Check\nPeriodic health check — no other trigger"));
    assert!(out.contains("exit without posting or touching the Briefing"));
    assert!(
        out.contains("Capacity: 2 non-terminal builds / 4 (max_concurrent_turns) — room for 2\n")
    );
    let q = out
        .find("### Unblocked Ready Tickets (promotion order)\n")
        .unwrap();
    let first = out
        .find("1. `T-9` [urgent] created 2026-12-01T09:00:00Z — `` Fix `it` ``")
        .unwrap();
    let second = out
        .find("2. `T-4` [normal] created 2026-11-20T08:00:00Z — `Title with @mention`")
        .unwrap();
    assert!(q < first && first < second);
    assert!(!out.ends_with('\n'));

    let coalesced = format_health_check_section(
        &HealthCheckSnapshot {
            only_trigger: false,
            ..s
        },
        now(),
    );
    assert!(coalesced.contains(
        "Periodic health check coalesced with other wakes this turn. Handle those normally"
    ));
    assert!(!coalesced.contains("no other trigger"));
}

#[test]
fn over_capacity_room_is_zero() {
    let mut s = snap(vec![], vec![], true);
    s.capacity_used = 6;
    let out = format_health_check_section(&s, now());
    assert!(
        out.contains("Capacity: 6 non-terminal builds / 4 (max_concurrent_turns) — room for 0")
    );
}

#[test]
fn empty_lists_render_none_and_queue_truncates() {
    let empty = format_health_check_section(&snap(vec![], vec![], true), now());
    assert!(
        empty.contains("### Unblocked Ready Tickets (promotion order)\n(none)\n### Builds\n(none)")
    );

    let queue: Vec<Ticket> = (0..HEALTH_CHECK_QUEUE_MAX_ITEMS + 3)
        .map(|i| ticket(&format!("T-{i}"), "normal", "2026-12-01T00:00:00Z", "t"))
        .collect();
    let out = format_health_check_section(&snap(queue, vec![], true), now());
    assert!(out.contains(&format!("{HEALTH_CHECK_QUEUE_MAX_ITEMS}. `T-49`")));
    assert!(!out.contains("`T-50`"));
    assert!(out.contains("(… 3 more; `ab ticket list --status ready`)"));
}

#[test]
fn build_lines_show_last_post_or_no_posts() {
    let posted = BuildHealthSignals {
        last_post: Some(("2026-12-05T05:00:00-05:00".into(), "coder:foo".into())),
        pending_wake: true,
        ..Default::default()
    };
    let out = format_health_check_section(
        &snap(
            vec![],
            vec![
                build("foo", "active", posted),
                build("bar", "ready_to_merge", BuildHealthSignals::default()),
            ],
            true,
        ),
        now(),
    );
    assert_eq!(
        line_for(&out, "foo"),
        "- `foo` (ticket `T-foo`) [active, stage=coding] last post 2026-12-05T10:00:00Z by `coder:foo` (42m ago) — running_turn=no pending_wake=yes armed_timer=no queued_job=no"
    );
    assert!(line_for(&out, "bar").contains("[ready_to_merge, stage=coding] no posts — "));
}

#[test]
fn orphaned_flag_for_every_non_terminal_status() {
    for status in ["active", "waiting", "blocked", "ready_to_merge"] {
        let out = format_health_check_section(
            &snap(
                vec![],
                vec![build("x", status, BuildHealthSignals::default())],
                true,
            ),
            now(),
        );
        assert!(
            line_for(&out, "x")
                .ends_with("— **ORPHANED** (no running turn, pending wake, or armed timer)"),
            "{status}: {out}"
        );
    }
}

#[test]
fn each_signal_alone_suppresses_orphaned_but_queued_job_does_not() {
    let cases = [
        (
            "running",
            BuildHealthSignals {
                running_turn: true,
                ..Default::default()
            },
            false,
        ),
        (
            "wake",
            BuildHealthSignals {
                pending_wake: true,
                ..Default::default()
            },
            false,
        ),
        (
            "timer",
            BuildHealthSignals {
                armed_timer: true,
                ..Default::default()
            },
            false,
        ),
        (
            "queued",
            BuildHealthSignals {
                queued_job: true,
                ..Default::default()
            },
            true,
        ),
    ];
    for (slug, signals, orphaned) in cases {
        let out = format_health_check_section(
            &snap(vec![], vec![build(slug, "active", signals)], true),
            now(),
        );
        assert_eq!(
            line_for(&out, slug).contains("ORPHANED"),
            orphaned,
            "{slug}"
        );
    }
}

#[test]
fn age_formatting() {
    let n = now();
    assert_eq!(age("2026-12-05T10:41:30Z", n).as_deref(), Some("<1m"));
    assert_eq!(age("2026-12-05T07:30:00Z", n).as_deref(), Some("3h12m"));
    assert_eq!(age("2026-12-03T06:00:00Z", n).as_deref(), Some("2d4h"));
    assert_eq!(age("2026-12-06T00:00:00Z", n), None);
    assert_eq!(age("garbage", n), None);
    assert_eq!(display_instant("garbage"), "garbage");
}

#[test]
fn snapshot_reads_board_and_marks_only_trigger() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
    let t = board.create_ticket("queued", "", "ready", "main").unwrap();
    board
        .create_build("alpha", None, "main", "ab/alpha", "/tmp/alpha", None, 10)
        .unwrap();
    let cfg = Config::default();
    let hc = Wake {
        reason: HEALTH_CHECK_REASON.into(),
        ..Default::default()
    };
    let msg = Wake {
        reason: "message".into(),
        ..Default::default()
    };
    let s = build_health_check_snapshot(&board, &cfg, std::slice::from_ref(&hc)).unwrap();
    assert!(s.only_trigger);
    assert_eq!(s.capacity_used, 1);
    assert_eq!(s.capacity_total, cfg.runtime.max_concurrent_turns);
    assert_eq!(
        s.queue.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
        vec![t.id]
    );
    assert_eq!(s.builds.len(), 1);
    assert!(s.builds[0].is_orphaned());
    let mixed = build_health_check_snapshot(&board, &cfg, &[hc, msg]).unwrap();
    assert!(!mixed.only_trigger);
}

#[test]
fn restart_line_follows_capacity() {
    use crate::board::restart::RestartMode;
    let mut s = snap(vec![], vec![], true);
    assert!(!format_health_check_section(&s, now()).contains("Restart"));
    s.restart = Some(RestartLine {
        running: "2.0.0-beta.3".into(),
        on_disk: Some("2.0.0".into()),
        pending_mode: None,
    });
    let out = format_health_check_section(&s, now());
    assert!(
        out.contains(
            "room for 4\nRestart ready: running 2.0.0-beta.3, 2.0.0 on disk\n### Unblocked"
        ),
        "{out}"
    );
    s.restart.as_mut().unwrap().pending_mode = Some(RestartMode::WhenIdle);
    let out = format_health_check_section(&s, now());
    assert!(
        out.contains(
            "Restart ready: running 2.0.0-beta.3, 2.0.0 on disk; restart pending (when_idle)\n"
        ),
        "{out}"
    );
    s.restart.as_mut().unwrap().on_disk = None;
    let out = format_health_check_section(&s, now());
    assert!(
        out.contains("room for 4\nRestart pending (when_idle)\n"),
        "{out}"
    );
}

#[test]
fn restart_line_reads_the_board() {
    use crate::board::restart::{RESTART_REQUEST_KEY, SUPERVISOR_RUNTIME_KEY};
    let tmp = tempfile::TempDir::new().unwrap();
    let mut b = Board::open_and_init(&tmp.path().join("board.db")).unwrap();
    assert_eq!(RestartLine::from_board(&b), None);
    b.set_setting(
        SUPERVISOR_RUNTIME_KEY,
        r#"{"v":1,"holder":"h","running_version":"1.0.0","on_disk_version":"1.0.0","checked_at":"x"}"#,
        "user",
    )
    .unwrap();
    assert_eq!(
        RestartLine::from_board(&b),
        None,
        "equal versions are not ready"
    );
    b.set_setting(
        SUPERVISOR_RUNTIME_KEY,
        r#"{"v":1,"holder":"h","running_version":"1.0.0","on_disk_version":"1.1.0","checked_at":"x"}"#,
        "user",
    )
    .unwrap();
    b.set_setting(
        RESTART_REQUEST_KEY,
        r#"{"v":1,"incarnation":"h","mode":"now","requested_by":"user","reason":"r","requested_at":"x"}"#,
        "user",
    )
    .unwrap();
    assert_eq!(
        RestartLine::from_board(&b).unwrap().render(),
        "Restart ready: running 1.0.0, 1.1.0 on disk; restart pending (now)"
    );
}
