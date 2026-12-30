use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Modifier};

use super::*;
use crate::board::restart::RESTART_SETTINGS_VERSION;
use crate::tui::app::{ScreenTab, parse_key_sequence};
use crate::tui::data::FeedLoadTarget;
use crate::tui::ui;

// ---- fixtures ---------------------------------------------------------------------------------

fn ticket(id: &str, title: &str, status: &str) -> Ticket {
    Ticket {
        id: id.to_string(),
        title: title.to_string(),
        body: String::new(),
        status: status.to_string(),
        target_branch: "main".to_string(),
        labels: Vec::new(),
        priority: "normal".to_string(),
        assignees: Vec::new(),
        blocked_by: Vec::new(),
        blockers_resolved: true,
        unresolved_blockers: Vec::new(),
        kind: "work".to_string(),
        parent_id: None,
        external_url: None,
        source: "local".to_string(),
        created_at: "2026-12-04T00:00:00Z".to_string(),
        updated_at: "2026-12-04T00:00:00Z".to_string(),
    }
}

fn build(slug: &str, status: &str, ticket_id: Option<&str>) -> Build {
    Build {
        repository_id: None,
        completion_mode: "automatic".into(),
        change_count: 1,
        project_lead_instance_id: "director".into(),
        id: format!("bld_{slug}"),
        slug: slug.to_string(),
        ticket_id: ticket_id.map(str::to_string),
        target_branch: Some("main".to_string()),
        branch: Some(format!("ab/{slug}")),
        worktree_path: Some(format!("/tmp/{slug}")),
        status: status.to_string(),
        stage: "coding".to_string(),
        summary: String::new(),
        head_sha: None,
        verify_receipt_id: None,
        verify_sha: None,
        verify_status: Some("none".to_string()),
        blocked_reason: None,
        turns_used: 0,
        turns_budget: 25,
        merge_approved_by: None,
        merge_approved_sha: None,
        merge_approved_at: None,
        pr_url: None,
        pr_number: None,
        pr_state: None,
        pr_head_sha: None,
        created_at: "2026-12-04T00:00:00Z".to_string(),
        updated_at: "2026-12-04T00:00:00Z".to_string(),
    }
}

fn repo_channel(id: &str) -> TuiChannelSummary {
    TuiChannelSummary {
        id: id.to_string(),
        kind: "repo".to_string(),
        build_id: None,
        pinned_summary: None,
        peer: None,
        archived_at: None,
    }
}

/// A build channel linked to `build_id` (ADR 028: the link, not the name, makes it a build's).
fn build_channel(id: &str, build_id: &str) -> TuiChannelSummary {
    TuiChannelSummary {
        id: id.to_string(),
        kind: "build".to_string(),
        build_id: Some(build_id.to_string()),
        pinned_summary: None,
        peer: None,
        archived_at: None,
    }
}

fn release(version: &str, body: &str) -> AvailableUpdate {
    AvailableUpdate {
        version: version.to_string(),
        tag: format!("v{version}"),
        html_url: format!("https://github.com/defrex/autobuild/releases/tag/v{version}"),
        name: None,
        body: body.to_string(),
        published_at: None,
    }
}

fn runtime(holder: &str, running: &str, on_disk: Option<&str>) -> SupervisorRuntime {
    SupervisorRuntime::new(holder, running, on_disk.map(str::to_string))
}

fn request(incarnation: &str, mode: RestartMode) -> RestartRequest {
    RestartRequest {
        v: RESTART_SETTINGS_VERSION,
        incarnation: incarnation.to_string(),
        mode,
        requested_by: "director".to_string(),
        reason: "test".to_string(),
        requested_at: "2026-12-04T00:00:00Z".to_string(),
    }
}

const NOTES: &str = "## Highlights\n\n- one\n- two\n\n## More\n\nline a\n\nline b\n\nline c\n\nline d\n\nline e\n\nline f\n\nline g\n\nline h\n\nline i\n\nline j\n\nline k\n\nline l\n\n## Tail\n\nthe end\n";

/// An App with a newer release available and nothing else.
fn available_app() -> App {
    let mut app = App::new(None);
    app.available_update = Some(Arc::new(release("9.9.9", NOTES)));
    app.channels = vec![repo_channel("general")];
    app
}

fn keys(app: &mut App, seq: &str) -> Vec<AppAction> {
    parse_key_sequence(seq)
        .unwrap()
        .into_iter()
        .map(|k| app.handle_key(k))
        .collect()
}

fn key(app: &mut App, seq: &str) -> AppAction {
    keys(app, seq).pop().unwrap()
}

fn render(app: &mut App, w: u16, h: u16) -> (HitRegions, String) {
    let (hits, _, out) = render_at_version(app, w, h, crate::updates::RUNNING_VERSION);
    (hits, out)
}

/// [`render`] with the header showing `version`, also returning the raw buffer for style checks.
fn render_at_version(
    app: &mut App,
    w: u16,
    h: u16,
    version: &str,
) -> (HitRegions, ratatui::buffer::Buffer, String) {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    let mut hits = HitRegions::default();
    terminal
        .draw(|frame| {
            hits = ui::render_with_version(frame, app, version);
        })
        .unwrap();
    app.sync_layout_metrics(&hits);
    let buf = terminal.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..h {
        for x in 0..w {
            out.push_str(buf.cell((x, y)).unwrap().symbol());
        }
        out.push('\n');
    }
    (hits, buf, out)
}

/// The header title, `Autobuild <RUNNING_VERSION>`.
fn title() -> String {
    format!("Autobuild {}", crate::updates::RUNNING_VERSION)
}

/// Display width in cells, measured the same way as the header layout.
fn cells(s: &str) -> usize {
    ratatui::text::Span::raw(s).width()
}

fn left_down(x: u16, y: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    }
}

fn click_rect(app: &mut App, rect: Rect, hits: &HitRegions) -> AppAction {
    app.handle_mouse(left_down(rect.x, rect.y), hits)
}

fn inputs<'a>(
    tickets: &'a [Ticket],
    builds: &'a [Build],
    channels: &'a [TuiChannelSummary],
) -> BadgeInputs<'a> {
    BadgeInputs {
        transient: None,
        running: None,
        prs: &[],
        supervisor_runtime: None,
        restart_request: None,
        restart_clicked: false,
        restart_job_in_flight: false,
        foreground: true,
        has_unsent_draft: false,
        tickets,
        builds,
        channels,
        available_update: None,
    }
}

// ---- 1. badge priority table ------------------------------------------------------------------

#[test]
fn badge_state_priority_table() {
    let up = release("2.0.1", "");
    let tickets = vec![ticket("#5", "Upgrade Autobuild to 2.0.1", "ready")];
    let rt_ready = runtime("h1", "2.0.0", Some("2.0.1"));
    let none: [Ticket; 0] = [];

    // restart_ready + open ticket + update → Restart.
    let mut i = inputs(&tickets, &[], &[]);
    i.supervisor_runtime = Some(&rt_ready);
    i.available_update = Some(&up);
    assert_eq!(
        badge_state(&i),
        Some(UpdateBadge::Restart {
            version: "2.0.1".into()
        })
    );
    // ticket + update → Upgrading.
    let mut i = inputs(&tickets, &[], &[]);
    i.available_update = Some(&up);
    assert!(matches!(
        badge_state(&i),
        Some(UpdateBadge::Upgrading { ref version, ref ticket_id, build_channel: None })
            if version == "2.0.1" && ticket_id == "#5"
    ));
    // update only → Available.
    let mut i = inputs(&none, &[], &[]);
    i.available_update = Some(&up);
    assert_eq!(
        badge_state(&i),
        Some(UpdateBadge::Available {
            version: "2.0.1".into()
        })
    );
    // nothing → None.
    assert_eq!(badge_state(&inputs(&none, &[], &[])), None);

    // A live `now` request → Restarting (even without a newer binary).
    let rt_plain = runtime("h1", "2.0.0", None);
    let now = request("h1", RestartMode::Now);
    let mut i = inputs(&none, &[], &[]);
    i.supervisor_runtime = Some(&rt_plain);
    i.restart_request = Some(&now);
    assert_eq!(badge_state(&i), Some(UpdateBadge::Restarting));

    // `when_idle`: foreground with a draft → pending; foreground clean → Restarting;
    // standalone → always pending.
    let idle = request("h1", RestartMode::WhenIdle);
    let mut i = inputs(&none, &[], &[]);
    i.supervisor_runtime = Some(&rt_ready);
    i.restart_request = Some(&idle);
    i.has_unsent_draft = true;
    assert_eq!(badge_state(&i), Some(UpdateBadge::RestartPending));
    i.has_unsent_draft = false;
    assert_eq!(badge_state(&i), Some(UpdateBadge::Restarting));
    i.foreground = false;
    assert_eq!(badge_state(&i), Some(UpdateBadge::RestartPending));

    // A request for another incarnation is ignored.
    let stale = request("old", RestartMode::Now);
    let mut i = inputs(&none, &[], &[]);
    i.supervisor_runtime = Some(&rt_ready);
    i.restart_request = Some(&stale);
    assert_eq!(
        badge_state(&i),
        Some(UpdateBadge::Restart {
            version: "2.0.1".into()
        })
    );
    let mut i = inputs(&none, &[], &[]);
    i.restart_request = Some(&now); // no runtime row at all
    assert_eq!(badge_state(&i), None);

    // An older or unparseable on-disk version → no Restart.
    for on_disk in ["1.9.0", "2.0.0", "garbage"] {
        let rt = runtime("h1", "2.0.0", Some(on_disk));
        let mut i = inputs(&none, &[], &[]);
        i.supervisor_runtime = Some(&rt);
        assert_eq!(badge_state(&i), None, "{on_disk}");
    }

    // The optimistic click and an in-flight restart job → Restarting.
    let mut i = inputs(&none, &[], &[]);
    i.restart_clicked = true;
    assert_eq!(badge_state(&i), Some(UpdateBadge::Restarting));
    let mut i = inputs(&none, &[], &[]);
    i.restart_job_in_flight = true;
    assert_eq!(badge_state(&i), Some(UpdateBadge::Restarting));
}

#[test]
fn badge_labels() {
    assert_eq!(
        UpdateBadge::Available {
            version: "2.0.1".into()
        }
        .label(),
        "↑ 2.0.1"
    );
    assert_eq!(
        UpdateBadge::Upgrading {
            version: "2.0.1".into(),
            ticket_id: "#1".into(),
            build_channel: None
        }
        .label(),
        "↑ Upgrading 2.0.1"
    );
    assert_eq!(
        UpdateBadge::Restart {
            version: "2.0.1".into()
        }
        .label(),
        "↻ Restart 2.0.1"
    );
    assert_eq!(UpdateBadge::Restarting.label(), "↻ Restarting…");
    assert_eq!(UpdateBadge::RestartPending.label(), "↻ Restart pending");
}

// ---- 2. open upgrade tickets ------------------------------------------------------------------

#[test]
fn upgrade_ticket_version_normalizes_and_excludes_skills_titles() {
    assert_eq!(
        upgrade_ticket_version("Upgrade Autobuild to 2.0.1").as_deref(),
        Some("2.0.1")
    );
    assert_eq!(
        upgrade_ticket_version("  upgrade autobuild TO v2.0.1-Beta.4 ").as_deref(),
        Some("2.0.1-beta.4")
    );
    assert_eq!(
        upgrade_ticket_version("UPGRADE AUTOBUILD TO V3.0.0").as_deref(),
        Some("3.0.0")
    );
    assert_eq!(
        upgrade_ticket_version("Upgrade Autobuild skills to 2.0.1"),
        None
    );
    assert_eq!(upgrade_ticket_version("Upgrade Autobuild to "), None);
    assert_eq!(upgrade_ticket_version("Upgrade Autobuild"), None);
    assert_eq!(upgrade_ticket_version("Upgrade Autobuildé to 1"), None);
    assert_eq!(upgrade_ticket_version("Fix the update badge"), None);
}

#[test]
fn open_upgrade_tickets_status_build_and_highest_version_rules() {
    let tickets = vec![
        ticket("#1", "Upgrade Autobuild to 2.0.1", "triage"),
        ticket("#2", "Upgrade Autobuild to 2.0.2", "ready"),
        ticket("#3", "Upgrade Autobuild to 2.0.3", "in_progress"),
        ticket("#4", "Upgrade Autobuild to 2.0.4", "done"),
        ticket("#5", "Upgrade Autobuild to 2.0.5", "closed"),
        ticket("#6", "Upgrade Autobuild to 2.0.6", "icebox"),
        ticket("#7", "Upgrade Autobuild skills to 9.0.0", "ready"),
        ticket("#8", "Upgrade Autobuild to 2.0.10", "done"),
        ticket("#9", "Upgrade Autobuild to 2.0.11", "done"),
        ticket("#10", "Upgrade Autobuild to 2.0.12", "done"),
    ];
    let builds = vec![
        build("live", "active", Some("#8")),
        build("merged", "merged", Some("#9")),
        build("aborted", "aborted", Some("#10")),
    ];
    let ids: Vec<&str> = open_upgrade_tickets(&tickets, &builds)
        .iter()
        .map(|o| o.ticket.id.as_str())
        .collect();
    assert_eq!(ids, vec!["#1", "#2", "#3", "#8"]);

    // SemVer ordering (2.0.10 > 2.0.3), not lexical.
    let top = highest_open_upgrade(&tickets, &builds).unwrap();
    assert_eq!(top.ticket.id, "#8");
    assert_eq!(top.version(), "2.0.10");
    assert_eq!(top.build.map(|b| b.slug.as_str()), Some("live"));

    // Build metadata does not affect precedence: equal versions keep the first in order.
    let meta = vec![
        ticket("#a", "Upgrade Autobuild to 2.1.0+a", "ready"),
        ticket("#b", "Upgrade Autobuild to 2.1.0+b", "ready"),
    ];
    let top = highest_open_upgrade(&meta, &[]).unwrap();
    assert_eq!(top.ticket.id, "#a");

    // `build_channel` only when the live build's channel exists.
    let channels = vec![repo_channel("general")];
    let i = inputs(&tickets, &builds, &channels);
    assert!(matches!(
        badge_state(&i),
        Some(UpdateBadge::Upgrading {
            build_channel: None,
            ..
        })
    ));
    let channels = vec![repo_channel("general"), build_channel("live", "bld_live")];
    let i = inputs(&tickets, &builds, &channels);
    assert!(matches!(
        badge_state(&i),
        Some(UpdateBadge::Upgrading { build_channel: Some(ref c), .. }) if c == "live"
    ));
    // A legacy `build-<slug>` channel resolves through the same link.
    let channels = vec![
        repo_channel("general"),
        build_channel("build-live", "bld_live"),
    ];
    let i = inputs(&tickets, &builds, &channels);
    assert!(matches!(
        badge_state(&i),
        Some(UpdateBadge::Upgrading { build_channel: Some(ref c), .. }) if c == "build-live"
    ));
}

// ---- 3. title and body ------------------------------------------------------------------------

#[test]
fn upgrade_ticket_title_and_body_text() {
    assert_eq!(upgrade_ticket_title("2.0.1"), "Upgrade Autobuild to 2.0.1");
    let body = upgrade_ticket_body("2.0.0", &release("2.0.1", "notes"));
    assert_eq!(
        body,
        "Upgrade Autobuild from `2.0.0` to `2.0.1`.\n\nRelease: https://github.com/defrex/autobuild/releases/tag/v2.0.1\n\nFollow `## Autobuild Upgrade Builds` in the Lead skill.\n"
    );
    for pm in ["npm", "bun", "brew", "cargo", "pnpm"] {
        assert!(!body.contains(pm), "{pm}");
    }
    // Layout-independent (#1667): the binary update ticket names no skill tree or skill command;
    // the Lead skill decides per layout whether skills are upgraded in the build.
    for layout_specific in [
        ".agents/skills",
        ".autobuild/skills",
        "skills upgrade",
        "personal",
    ] {
        assert!(!body.contains(layout_specific), "{layout_specific}");
    }
}

// ---- 6. draft flag ----------------------------------------------------------------------------

#[test]
fn draft_flag_lifecycle_with_modal_and_jobs() {
    let mut app = available_app();
    assert!(!app.has_unsent_draft());
    assert!(!app.modal_open());
    key(&mut app, "u");
    assert!(app.modal_open());
    assert!(app.has_unsent_draft());
    key(&mut app, "Esc");
    assert!(!app.modal_open());
    assert!(!app.has_unsent_draft());

    key(&mut app, "u");
    let AppAction::RunUpgrade { job_id, .. } = key(&mut app, "Enter") else {
        panic!("expected an upgrade job");
    };
    key(&mut app, "Esc");
    assert!(!app.modal_open());
    assert!(app.has_unsent_draft(), "an in-flight job counts");
    app.apply_update_job_result(UpdateJobDone {
        id: job_id,
        result: UpdateJobResult::FileFailed {
            error: "boom".into(),
            context: "branch".into(),
        },
    });
    assert!(!app.has_unsent_draft());
}

// ---- 7. modal keys ----------------------------------------------------------------------------

#[test]
fn modal_keys_focus_scroll_close_and_inert_keys() {
    let mut app = available_app();
    key(&mut app, "u");
    let focus = |app: &App| app.update_modal.as_ref().unwrap().focus;
    assert_eq!(focus(&app), UpdateButton::Upgrade);
    for (k, want) in [
        ("Tab", UpdateButton::Cancel),
        ("Tab", UpdateButton::Upgrade),
        ("Right", UpdateButton::Cancel),
        ("Left", UpdateButton::Upgrade),
        ("Shift+Tab", UpdateButton::Cancel),
        ("h", UpdateButton::Upgrade),
        ("l", UpdateButton::Cancel),
    ] {
        key(&mut app, k);
        assert_eq!(focus(&app), want, "{k}");
    }

    // Scroll clamps to the rendered bound.
    let (_, _) = render(&mut app, 100, 30);
    let max = app.update_modal.as_ref().unwrap().max_scroll;
    assert!(max > 8, "notes must scroll at 100x30 (max {max})");
    let scroll = |app: &App| app.update_modal.as_ref().unwrap().scroll;
    key(&mut app, "j");
    key(&mut app, "Down");
    assert_eq!(scroll(&app), 2);
    key(&mut app, "k");
    assert_eq!(scroll(&app), 1);
    key(&mut app, "Up");
    key(&mut app, "Up");
    assert_eq!(scroll(&app), 0);
    key(&mut app, "PageDown");
    assert_eq!(scroll(&app), 8);
    keys(
        &mut app,
        "PageDown,PageDown,PageDown,PageDown,PageDown,PageDown",
    );
    assert_eq!(scroll(&app), max);
    key(&mut app, "PageUp");
    assert_eq!(scroll(&app), max - 8);

    // `q`, `i`, digits and paste are inert.
    let tab_before = app.active_tab();
    for k in ["q", "i", "2", "f", "u"] {
        assert_eq!(key(&mut app, k), AppAction::None, "{k}");
    }
    assert!(!app.should_quit);
    assert!(app.update_modal.is_some());
    assert_eq!(app.active_tab(), tab_before);
    assert_eq!(app.handle_paste("hello"), AppAction::None);
    assert!(!app.draft_for("general").has_draft());

    // Enter on Cancel closes; the badge stays Available.
    key(&mut app, "Tab");
    if focus(&app) != UpdateButton::Cancel {
        key(&mut app, "Tab");
    }
    key(&mut app, "Enter");
    assert!(app.update_modal.is_none());
    assert!(matches!(
        app.update_badge(),
        Some(UpdateBadge::Available { .. })
    ));
    // Esc closes too.
    key(&mut app, "u");
    key(&mut app, "Esc");
    assert!(app.update_modal.is_none());
    assert!(matches!(
        app.update_badge(),
        Some(UpdateBadge::Available { .. })
    ));

    // Ctrl-C quits even with the modal open.
    key(&mut app, "u");
    assert_eq!(key(&mut app, "Ctrl+c"), AppAction::Quit);
}

#[test]
fn u_opens_from_non_composer_surfaces_and_types_in_composers() {
    // Builds pane (the default focus).
    let mut app = available_app();
    assert_eq!(app.dashboard_focus, crate::tui::app::DashboardFocus::Agents);
    key(&mut app, "u");
    assert!(app.update_modal.is_some(), "Builds");

    // Tab bar.
    let mut app = available_app();
    key(&mut app, "Esc");
    assert!(app.tabs_focused);
    key(&mut app, "u");
    assert!(app.update_modal.is_some(), "tabs");

    // Tickets list.
    let mut app = available_app();
    app.tickets = vec![ticket("#1", "Something", "ready")];
    key(&mut app, "2");
    assert_eq!(app.active_tab(), ScreenTab::Tickets);
    key(&mut app, "u");
    assert!(app.update_modal.is_some(), "Tickets");

    // Channel list.
    let mut app = available_app();
    key(&mut app, "Tab");
    assert_eq!(app.active_tab(), ScreenTab::Dashboard);
    assert!(!app.is_feed_channel_composer_active());
    key(&mut app, "u");
    assert!(app.update_modal.is_some(), "channel list");

    // Dashboard composer types `u`.
    let mut app = available_app();
    key(&mut app, "i");
    key(&mut app, "u");
    assert!(app.update_modal.is_none());
    assert_eq!(app.draft_for("general").text(), "u");

    // A non-`#general` channel composer types `u`.
    let mut app = available_app();
    app.selected_feed = FeedLoadTarget::Channel("merges".into());
    app.dashboard_focus = crate::tui::app::DashboardFocus::Channel;
    assert!(app.is_feed_channel_composer_active());
    key(&mut app, "u");
    assert!(app.update_modal.is_none());
    assert_eq!(app.draft_for("merges").text(), "u");

    // Inert when the badge is not Available.
    let mut app = App::new(None);
    key(&mut app, "u");
    assert!(app.update_modal.is_none());
    let mut app = available_app();
    app.tickets = vec![ticket("#1", "Upgrade Autobuild to 9.9.9", "ready")];
    key(&mut app, "u");
    assert!(app.update_modal.is_none());
}

// ---- 9. admission and correlation -------------------------------------------------------------

fn start_upgrade(app: &mut App) -> u64 {
    key(app, "u");
    match key(app, "Enter") {
        AppAction::RunUpgrade { job_id, update, .. } => {
            assert_eq!(update.version, "9.9.9");
            job_id
        }
        other => panic!("expected RunUpgrade, got {other:?}"),
    }
}

#[test]
fn esc_reopen_enter_during_filing_submits_nothing_and_shows_filing() {
    let mut app = available_app();
    let job = start_upgrade(&mut app);
    assert_eq!(app.status_notice.as_deref(), Some("Upgrading Autobuild…"));
    assert_eq!(key(&mut app, "Enter"), AppAction::None, "double Enter");
    key(&mut app, "Esc");
    assert!(app.has_unsent_draft());
    key(&mut app, "u");
    assert!(app.has_unsent_draft());
    assert_eq!(key(&mut app, "Enter"), AppAction::None);
    let (_, frame) = render(&mut app, 120, 40);
    assert!(frame.contains("[Upgrading…]"), "{frame}");
    assert!(!frame.contains("[Upgrade]"));
    assert_eq!(app.update_jobs.in_flight().unwrap().id, job);
}

#[test]
fn restart_click_waits_for_filing_then_admits_next_job() {
    let mut app = available_app();
    let job1 = start_upgrade(&mut app);
    key(&mut app, "Esc");
    // A newer binary appears while filing: the Restart badge shows, but clicking waits.
    app.supervisor_runtime = Some(runtime("h1", "2.0.0", Some("9.9.9")));
    assert!(matches!(
        app.update_badge(),
        Some(UpdateBadge::Restart { .. })
    ));
    assert_eq!(app.activate_update_badge(), AppAction::None);
    assert_eq!(
        app.status_notice.as_deref(),
        Some("Wait for the upgrade to finish")
    );
    app.apply_update_job_result(UpdateJobDone {
        id: job1,
        result: UpdateJobResult::FileFailed {
            error: "boom".into(),
            context: "branch".into(),
        },
    });
    let AppAction::RequestRestartNow { job_id, version } = app.activate_update_badge() else {
        panic!("expected a restart request");
    };
    assert_eq!(job_id, job1 + 1);
    assert_eq!(version.as_deref(), Some("9.9.9"));
    assert!(app.has_unsent_draft());
    assert_eq!(app.update_badge(), Some(UpdateBadge::Restarting));
    // A second click while the request is in flight does nothing.
    assert_eq!(app.activate_update_badge(), AppAction::None);
    assert_eq!(
        app.status_notice.as_deref(),
        Some("Restart already in progress")
    );
    // `[Upgrade]` in a modal while the restart request is in flight is refused too.
    app.next_update_modal_id += 1;
    app.update_modal = Some(UpdateModal {
        details: None,
        read_only: false,
        id: app.next_update_modal_id,
        update: Arc::new(release("9.9.9", NOTES)),
        current: "2.0.0".into(),
        scroll: 0,
        max_scroll: 0,
        measured: false,
        focus: UpdateButton::Upgrade,
    });
    assert_eq!(key(&mut app, "Enter"), AppAction::None);
    assert_eq!(
        app.status_notice.as_deref(),
        Some("Restart request in progress")
    );
    key(&mut app, "Esc");
    assert!(
        app.has_unsent_draft(),
        "pending until the last job finishes"
    );
    app.apply_update_job_result(UpdateJobDone {
        id: job_id,
        result: UpdateJobResult::RestartRequested,
    });
    assert!(!app.update_jobs.busy());
    assert!(!app.has_unsent_draft());
}

#[test]
fn stale_result_ids_change_nothing() {
    let mut app = available_app();
    let job = start_upgrade(&mut app);
    app.status_notice = None;
    let refresh = app.apply_update_job_result(UpdateJobDone {
        id: job + 7,
        result: UpdateJobResult::UpgradeFailed("stale".into()),
    });
    assert!(!refresh);
    assert_eq!(app.update_jobs.in_flight().unwrap().id, job);
    assert!(app.has_unsent_draft());
    assert!(app.update_modal.is_some());
    assert_eq!(app.status_notice, None);
}

#[test]
fn old_results_never_disturb_a_reopened_modal() {
    // FileFailed: modal B keeps scroll and focus; `[Upgrade]` is enabled again.
    let mut app = available_app();
    let job = start_upgrade(&mut app);
    key(&mut app, "Esc");
    key(&mut app, "u");
    render(&mut app, 100, 30);
    keys(&mut app, "j,j,Tab");
    let before = app.update_modal.clone().unwrap();
    app.apply_update_job_result(UpdateJobDone {
        id: job,
        result: UpdateJobResult::FileFailed {
            error: "boom".into(),
            context: "branch".into(),
        },
    });
    let after = app.update_modal.clone().unwrap();
    assert_eq!(
        (after.id, after.scroll, after.focus),
        (before.id, before.scroll, before.focus)
    );
    assert!(app.status_notice_warn);
    assert_eq!(
        app.status_notice.as_deref(),
        Some("Upgrade ticket failed: boom (check Tickets before retrying)")
    );
    key(&mut app, "Tab");
    assert!(matches!(
        key(&mut app, "Enter"),
        AppAction::RunUpgrade { .. }
    ));

    // AlreadyOpen from modal A while modal B is open: B closes, no navigation.
    let mut app = available_app();
    app.tickets = vec![ticket("#1", "Unrelated", "ready")];
    let job = start_upgrade(&mut app);
    key(&mut app, "Esc");
    key(&mut app, "u");
    app.tickets
        .push(ticket("#42", "Upgrade Autobuild to 9.9.9", "ready"));
    app.apply_update_job_result(UpdateJobDone {
        id: job,
        result: already_open_42(),
    });
    assert!(app.update_modal.is_none());
    assert_eq!(app.active_tab(), ScreenTab::Dashboard);
    assert_eq!(
        app.status_notice.as_deref(),
        Some("Upgrade ticket #42 is already open")
    );

    // AlreadyOpen with modal A still open: navigates to Tickets on that ticket.
    let mut app = available_app();
    let job = start_upgrade(&mut app);
    app.tickets
        .push(ticket("#42", "Upgrade Autobuild to 9.9.9", "ready"));
    app.apply_update_job_result(UpdateJobDone {
        id: job,
        result: already_open_42(),
    });
    assert!(app.update_modal.is_none());
    assert_eq!(app.active_tab(), ScreenTab::Tickets);
    assert_eq!(app.selected_ticket_id.as_deref(), Some("#42"));
    assert_eq!(app.tickets.iter().filter(|t| t.id == "#42").count(), 1);
}

#[test]
fn already_open_navigates_to_a_ticket_this_app_has_not_polled_yet() {
    // Another session filed #42 after this App's last poll: the worker's re-check finds it,
    // but `app.tickets` does not have it yet. The initiating modal is still open.
    let mut app = available_app();
    app.tickets = vec![ticket("#1", "Unrelated", "ready")];
    let job = start_upgrade(&mut app);
    assert!(!app.tickets.iter().any(|t| t.id == "#42"));
    let refresh = app.apply_update_job_result(UpdateJobDone {
        id: job,
        result: already_open_42(),
    });
    assert!(refresh);
    assert!(app.update_modal.is_none());
    assert_eq!(app.active_tab(), ScreenTab::Tickets);
    assert_eq!(app.selected_ticket_id.as_deref(), Some("#42"));
    assert_eq!(
        app.status_notice.as_deref(),
        Some("Upgrade ticket #42 is already open")
    );
    assert!(matches!(
        app.update_badge(),
        Some(UpdateBadge::Upgrading { ref ticket_id, .. }) if ticket_id == "#42"
    ));

    // Same race after Esc and reopening: the ticket is known, but nobody is pulled away.
    let mut app = available_app();
    app.tickets = vec![ticket("#1", "Unrelated", "ready")];
    let job = start_upgrade(&mut app);
    key(&mut app, "Esc");
    key(&mut app, "u");
    app.apply_update_job_result(UpdateJobDone {
        id: job,
        result: already_open_42(),
    });
    assert!(app.update_modal.is_none());
    assert_eq!(app.active_tab(), ScreenTab::Dashboard);
    assert!(app.tickets.iter().any(|t| t.id == "#42"));

    // Same race after Esc with no modal reopened: no navigation either.
    let mut app = available_app();
    let job = start_upgrade(&mut app);
    key(&mut app, "Esc");
    app.apply_update_job_result(UpdateJobDone {
        id: job,
        result: already_open_42(),
    });
    assert_eq!(app.active_tab(), ScreenTab::Dashboard);
}

fn already_open_42() -> UpdateJobResult {
    UpdateJobResult::AlreadyOpen {
        ticket: Box::new(ticket("#42", "Upgrade Autobuild to 9.9.9", "ready")),
        version: "9.9.9".into(),
    }
}

// ---- 11. applying results ---------------------------------------------------------------------

#[test]
fn sync_pending_clears_failed_upgrade_on_reopen() {
    let mut app = available_app();
    let id = start_upgrade(&mut app);
    app.apply_update_job_result(UpdateJobDone {
        id,
        result: UpdateJobResult::UpgradeFailed("first attempt broke".into()),
    });
    let (_, frame) = render(&mut app, 120, 40);
    assert!(frame.contains("Upgrade failed"), "{frame}");
    assert!(frame.contains("first attempt broke"));
    assert!(frame.contains("[Retry]"));
    let other = app.update_jobs.details["9.9.9"].clone();
    app.update_jobs.details.insert("9.9.8".into(), other);

    let AppAction::RunUpgrade { job_id, update, .. } = key(&mut app, "Enter") else {
        panic!("expected an upgrade retry");
    };
    assert_eq!(update.version, "9.9.9");
    assert_ne!(job_id, id);
    let refresh = app.apply_update_job_result(UpdateJobDone {
        id: job_id,
        result: UpdateJobResult::SyncPending("waiting".into()),
    });
    assert!(refresh);
    assert!(app.update_modal.is_none());
    assert_eq!(
        app.status_notice.as_deref(),
        Some("Upgrade merged. Dependency sync pending. waiting")
    );
    assert!(!app.status_notice_warn);

    // Reopen before the requested refresh updates the available version.
    key(&mut app, "u");
    let (_, frame) = render(&mut app, 120, 40);
    assert!(frame.contains("[Upgrade]"), "{frame}");
    assert!(!frame.contains("Upgrade failed"));
    assert!(!frame.contains("first attempt broke"));
    assert!(!frame.contains("[Retry]"));
    assert!(app.update_modal.as_ref().unwrap().details.is_none());
    assert!(!app.update_jobs.details.contains_key("9.9.9"));
    assert!(app.update_jobs.details.contains_key("9.9.8"));
}

#[test]
fn filed_closes_modal_and_switches_badge_to_upgrading() {
    let mut app = available_app();
    let job = start_upgrade(&mut app);
    let refresh = app.apply_update_job_result(UpdateJobDone {
        id: job,
        result: UpdateJobResult::Filed(Box::new(ticket(
            "#77",
            "Upgrade Autobuild to 9.9.9",
            "ready",
        ))),
    });
    assert!(refresh);
    assert!(app.update_modal.is_none());
    assert!(!app.status_notice_warn);
    assert_eq!(
        app.status_notice.as_deref(),
        Some("Filed #77: Upgrade Autobuild to 9.9.9")
    );
    assert!(matches!(
        app.update_badge(),
        Some(UpdateBadge::Upgrading { ref ticket_id, .. }) if ticket_id == "#77"
    ));
    assert!(!app.has_unsent_draft());
}

#[test]
fn fast_duplicate_check_navigates_without_a_job() {
    let mut app = available_app();
    key(&mut app, "u");
    // Another session filed while the modal was open.
    app.tickets = vec![ticket("#9", "Upgrade Autobuild to 9.9.9", "triage")];
    assert!(!matches!(
        key(&mut app, "Enter"),
        AppAction::RunUpgrade { .. }
    ));
    assert!(!app.update_jobs.busy());
    assert!(app.update_modal.is_none());
    assert_eq!(app.active_tab(), ScreenTab::Tickets);
    assert_eq!(app.selected_ticket_id.as_deref(), Some("#9"));
    assert_eq!(
        app.status_notice.as_deref(),
        Some("Upgrade ticket #9 is already open")
    );
}

#[test]
fn restart_results_clear_or_keep_the_optimistic_state() {
    let mut app = App::new(None);
    app.supervisor_runtime = Some(runtime("h1", "2.0.0", Some("2.0.1")));
    let AppAction::RequestRestartNow { job_id, version } = app.activate_update_badge() else {
        panic!("expected a restart request");
    };
    assert_eq!(version.as_deref(), Some("2.0.1"));
    assert!(app.restart_clicked);
    app.apply_update_job_result(UpdateJobDone {
        id: job_id,
        result: UpdateJobResult::NoSupervisor,
    });
    assert!(!app.restart_clicked);
    assert!(app.status_notice_warn);
    assert_eq!(
        app.status_notice.as_deref(),
        Some("No ab up supervisor is running; start ab up to restart")
    );
    assert_eq!(
        app.update_badge(),
        Some(UpdateBadge::Restart {
            version: "2.0.1".into()
        })
    );

    let AppAction::RequestRestartNow { job_id, .. } = app.activate_update_badge() else {
        panic!("expected a restart request");
    };
    app.apply_update_job_result(UpdateJobDone {
        id: job_id,
        result: UpdateJobResult::RestartFailed("disk full".into()),
    });
    assert!(!app.restart_clicked);
    assert_eq!(
        app.status_notice.as_deref(),
        Some("Restart failed: disk full")
    );

    let AppAction::RequestRestartNow { job_id, .. } = app.activate_update_badge() else {
        panic!("expected a restart request");
    };
    app.apply_update_job_result(UpdateJobDone {
        id: job_id,
        result: UpdateJobResult::RestartRequested,
    });
    assert_eq!(
        app.status_notice.as_deref(),
        Some("Restart requested (2.0.1)")
    );
    // Still Restarting until a snapshot shows the live `now` request…
    assert_eq!(app.update_badge(), Some(UpdateBadge::Restarting));
    app.apply_restart_rows(
        Some(runtime("h1", "2.0.0", Some("2.0.1"))),
        Some(request("h1", RestartMode::WhenIdle)),
    );
    assert!(app.restart_clicked, "a stale when_idle request is not ours");
    app.apply_restart_rows(
        Some(runtime("h1", "2.0.0", Some("2.0.1"))),
        Some(request("h1", RestartMode::Now)),
    );
    assert!(!app.restart_clicked);
    assert_eq!(app.update_badge(), Some(UpdateBadge::Restarting));

    // …or the supervisor incarnation it targeted is gone (a fast restart).
    let mut app = App::new(None);
    app.supervisor_runtime = Some(runtime("h1", "2.0.0", Some("2.0.1")));
    let AppAction::RequestRestartNow { job_id, .. } = app.activate_update_badge() else {
        panic!("expected a restart request");
    };
    app.apply_update_job_result(UpdateJobDone {
        id: job_id,
        result: UpdateJobResult::RestartRequested,
    });
    app.apply_restart_rows(Some(runtime("h2", "2.0.1", None)), None);
    assert!(!app.restart_clicked);
    assert_eq!(app.update_badge(), None);
}

#[test]
fn restart_rows_seen_while_the_request_was_in_flight_still_retire_the_click() {
    let mut app = App::new(None);
    app.supervisor_runtime = Some(runtime("h1", "2.0.0", Some("2.0.1")));
    let AppAction::RequestRestartNow { job_id, .. } = app.activate_update_badge() else {
        panic!("expected a restart request");
    };
    // The regular poll picks up the job's own `now` row before the loop consumes the result.
    app.apply_restart_rows(
        Some(runtime("h1", "2.0.0", Some("2.0.1"))),
        Some(request("h1", RestartMode::Now)),
    );
    assert!(app.restart_clicked, "the job is still in flight");
    app.apply_update_job_result(UpdateJobDone {
        id: job_id,
        result: UpdateJobResult::RestartRequested,
    });
    assert!(!app.restart_clicked);
    assert_eq!(app.update_badge(), Some(UpdateBadge::Restarting));
    // A second click while the live `now` request stands still only notices.
    assert_eq!(app.activate_update_badge(), AppAction::None);
    assert_eq!(
        app.status_notice.as_deref(),
        Some("Restart already in progress")
    );
    // `ab restart --cancel` deletes the request; the plain Restart badge comes back.
    app.apply_restart_rows(Some(runtime("h1", "2.0.0", Some("2.0.1"))), None);
    assert_eq!(
        app.update_badge(),
        Some(UpdateBadge::Restart {
            version: "2.0.1".into()
        })
    );
}

#[test]
fn live_now_request_click_only_notices() {
    let mut app = App::new(None);
    app.supervisor_runtime = Some(runtime("h1", "2.0.0", Some("2.0.1")));
    app.restart_request = Some(request("h1", RestartMode::Now));
    assert_eq!(app.activate_update_badge(), AppAction::None);
    assert!(!app.update_jobs.busy());
    assert_eq!(
        app.status_notice.as_deref(),
        Some("Restart already in progress")
    );
    // Clicking `↻ Restart pending` sends `now` (explicit user intent overrides the deferral).
    app.restart_request = Some(request("h1", RestartMode::WhenIdle));
    app.restart_foreground = false;
    assert_eq!(app.update_badge(), Some(UpdateBadge::RestartPending));
    assert!(matches!(
        app.activate_update_badge(),
        AppAction::RequestRestartNow { .. }
    ));
}

// ---- 12. Upgrading navigation -----------------------------------------------------------------

#[test]
fn upgrading_badge_click_navigates_to_build_feed_or_issue() {
    let mut app = available_app();
    app.tickets = vec![ticket("#5", "Upgrade Autobuild to 9.9.9", "ready")];
    let (hits, frame) = render(&mut app, 120, 20);
    assert!(frame.contains("↑ Upgrading 9.9.9"), "{frame}");
    let rect = hits.update_badge.expect("badge hit region");
    click_rect(&mut app, rect, &hits);
    assert_eq!(app.active_tab(), ScreenTab::Tickets);
    assert_eq!(app.selected_ticket_id.as_deref(), Some("#5"));

    let mut app = available_app();
    app.tickets = vec![ticket("#5", "Upgrade Autobuild to 9.9.9", "in_progress")];
    app.builds = vec![build("up", "active", Some("#5"))];
    app.channels.push(build_channel("build-up", "bld_up"));
    let (hits, _) = render(&mut app, 120, 20);
    click_rect(&mut app, hits.update_badge.unwrap(), &hits);
    assert_eq!(app.active_tab(), ScreenTab::Dashboard);
    assert_eq!(
        app.selected_feed,
        FeedLoadTarget::Channel("build-up".into())
    );
}

// ---- rendering and mouse ----------------------------------------------------------------------

#[test]
fn modal_mouse_buttons_wheel_and_swallowed_clicks() {
    let mut app = available_app();
    let (hits, _) = render(&mut app, 120, 40);
    // Clicking the badge opens the modal.
    click_rect(&mut app, hits.update_badge.unwrap(), &hits);
    assert!(app.update_modal.is_some());
    let (hits, frame) = render(&mut app, 120, 40);
    assert!(frame.contains("Autobuild Update · "), "{frame}");
    let mh = hits.update_modal.unwrap();

    // The wheel over the modal scrolls; outside it does nothing.
    let wheel = |kind: MouseEventKind, x: u16, y: u16| MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(
        wheel(MouseEventKind::ScrollDown, mh.body.x, mh.body.y),
        &hits,
    );
    assert_eq!(app.update_modal.as_ref().unwrap().scroll, 3);
    app.handle_mouse(wheel(MouseEventKind::ScrollDown, 0, 39), &hits);
    assert_eq!(app.update_modal.as_ref().unwrap().scroll, 3);
    app.handle_mouse(wheel(MouseEventKind::ScrollUp, mh.body.x, mh.body.y), &hits);
    assert_eq!(app.update_modal.as_ref().unwrap().scroll, 0);

    // Outside clicks and tab clicks are swallowed.
    let (tab_rect, _) = hits.tab_regions[1];
    assert_eq!(click_rect(&mut app, tab_rect, &hits), AppAction::None);
    app.handle_mouse(left_down(0, 39), &hits);
    assert!(app.update_modal.is_some());
    assert_eq!(app.active_tab(), ScreenTab::Dashboard);

    // `[Cancel]` closes, `[Upgrade]` files.
    click_rect(&mut app, mh.cancel.unwrap(), &hits);
    assert!(app.update_modal.is_none());
    let (hits, _) = render(&mut app, 120, 40);
    click_rect(&mut app, hits.update_badge.unwrap(), &hits);
    let (hits, _) = render(&mut app, 120, 40);
    assert!(matches!(
        click_rect(&mut app, hits.update_modal.unwrap().upgrade.unwrap(), &hits),
        AppAction::RunUpgrade { .. }
    ));
}

#[test]
fn modal_renders_fallback_body_and_strips_escape_sequences() {
    let mut app = App::new(None);
    app.available_update = Some(Arc::new(release("9.9.9", "  \n ")));
    key(&mut app, "u");
    let (_, frame) = render(&mut app, 120, 30);
    assert!(
        frame.contains("Release v9.9.9 (https://github.com/defrex/autobuild/releases/tag/v9.9.9)"),
        "{frame}"
    );

    let mut app = App::new(None);
    app.available_update = Some(Arc::new(release(
        "9.9.9",
        "## Red\n\n\x1b[31mdanger\x1b[0m text\n",
    )));
    key(&mut app, "u");
    let (_, frame) = render(&mut app, 120, 30);
    assert!(frame.contains("danger"), "{frame}");
    assert!(!frame.contains('\x1b'));
    assert!(frame.contains("Red") && !frame.contains("## Red"));
}

#[test]
fn header_badge_omitted_when_tabs_need_the_room() {
    let mut app = available_app();
    let (hits, frame) = render(&mut app, 120, 20);
    let header = frame.lines().next().unwrap().to_string();
    let title = title();
    assert!(header.starts_with(&format!("{title}  ↑ 9.9.9")), "{header}");
    let rect = hits.update_badge.unwrap();
    let badge_x = u16::try_from(cells(&title) + 2).unwrap();
    assert_eq!(
        (rect.x, rect.width),
        (badge_x, "↑ 9.9.9".chars().count() as u16)
    );

    // Find the first width where the tabs fit (full layout) but the badge does not.
    let mut plain = App::new(None);
    let tabs_at = |app: &mut App, w: u16| {
        let (hits, _) = render(app, w, 20);
        hits.tab_regions
            .iter()
            .map(|(r, _)| r.x)
            .collect::<Vec<_>>()
    };
    let mut narrow = None;
    for w in (20..120).rev() {
        let (hits, _) = render(&mut app, w, 20);
        if hits.update_badge.is_none() {
            narrow = Some(w);
            break;
        }
    }
    let w = narrow.expect("some width drops the badge");
    assert_eq!(tabs_at(&mut app, w), tabs_at(&mut plain, w));
    let (hits, frame) = render(&mut app, w, 20);
    assert!(!frame.lines().next().unwrap().contains('↑'));
    // A click where the badge would have been does nothing.
    assert_eq!(
        app.handle_mouse(left_down(badge_x, 0), &hits),
        AppAction::None
    );
    assert!(app.update_modal.is_none());
}

#[test]
fn badge_width_threshold_tracks_version_length() {
    let tabs = "   Dashboard   Tickets";
    // Short release, a 12-char prerelease (the former 81-column boundary), and longer ones.
    for v in [
        "2.0.1",
        "9.9.9",
        "2.0.0-beta.4",
        "2.1.0-beta.12",
        "10.20.300-rc.1",
    ] {
        let mut app = App::new(Some("update".into()));
        app.available_update = Some(Arc::new(release(v, NOTES)));
        // `Autobuild <version> [FIXTURE: update]` + badge gap + `↑ <v>` + tabs + 2-cell minimum gap.
        let w = ratatui::text::Span::raw(format!("{} [FIXTURE: update]", title())).width()
            + ratatui::text::Span::raw("  ").width()
            + ratatui::text::Span::raw(format!("↑ {v}")).width()
            + ratatui::text::Span::raw(" Dashboard   Tickets ").width()
            + 2;
        let w = u16::try_from(w).unwrap();

        let (hits, frame) = render(&mut app, w, 20);
        let header = frame.lines().next().unwrap().trim_end();
        assert!(
            header.starts_with(&format!("{}  ↑ {v} [FIXTURE: update]", title())),
            "{v} @ {w}: {header}"
        );
        assert!(header.ends_with(tabs), "{v} @ {w}: {header}");
        assert!(hits.update_badge.is_some(), "{v} @ {w}");

        let (hits, frame) = render(&mut app, w - 1, 20);
        let header = frame.lines().next().unwrap().trim_end();
        assert!(
            header.starts_with(&format!("{} [FIXTURE: update]", title())),
            "{v} @ {}: {header}",
            w - 1
        );
        assert!(!header.contains('↑'), "{v} @ {}: {header}", w - 1);
        assert!(header.ends_with(tabs), "{v} @ {}: {header}", w - 1);
        assert!(hits.update_badge.is_none(), "{v} @ {}", w - 1);
    }
}

#[test]
fn modal_open_key_is_unaffected_by_modifiers() {
    let mut app = available_app();
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::ALT));
    assert!(app.update_modal.is_none());
}

#[test]
fn header_title_is_bold_white_and_version_is_muted() {
    for version in [crate::updates::RUNNING_VERSION, "2.0.1-alpha.3"] {
        let mut app = App::new(None);
        let (_, buf, frame) = render_at_version(&mut app, 120, 20, version);
        let header = frame.lines().next().unwrap();
        assert!(
            header.starts_with(&format!("Autobuild {version}   ")),
            "{version}: {header}"
        );
        for x in 0..9u16 {
            let cell = buf.cell((x, 0)).unwrap();
            assert_eq!(cell.fg, Color::White, "{version} @ {x}");
            assert!(cell.modifier.contains(Modifier::BOLD), "{version} @ {x}");
        }
        let end = 9 + 1 + u16::try_from(cells(version)).unwrap();
        for x in 9..end {
            let cell = buf.cell((x, 0)).unwrap();
            assert_eq!(cell.fg, Color::DarkGray, "{version} @ {x}");
            assert!(!cell.modifier.contains(Modifier::BOLD), "{version} @ {x}");
        }
    }
}

#[test]
fn prerelease_version_renders_intact_and_drives_badge_and_fallback() {
    let v = "2.0.1-alpha.3";
    let title = format!("Autobuild {v}");
    let tabs = "   Dashboard   Tickets";
    let tabs_w = cells(" Dashboard   Tickets ") + 2;
    let header_of = |frame: &str| frame.lines().next().unwrap().trim_end().to_string();

    // (a) The full prerelease title, then the badge, then the fixture label.
    let mut app = App::new(Some("update".into()));
    app.available_update = Some(Arc::new(release("9.9.9", NOTES)));
    let (hits, _, frame) = render_at_version(&mut app, 120, 20, v);
    let header = header_of(&frame);
    assert!(
        header.starts_with(&format!("{title}  ↑ 9.9.9 [FIXTURE: update]")),
        "{header}"
    );
    let x = hits.update_badge.unwrap().x;
    assert_eq!(usize::from(x), cells(&title) + 2);
    // The version's trailing `3` and the gap before the badge are not the badge.
    for miss in [x - 3, x - 1] {
        assert_eq!(app.handle_mouse(left_down(miss, 0), &hits), AppAction::None);
        assert!(app.update_modal.is_none(), "click at {miss}");
    }
    app.handle_mouse(left_down(x, 0), &hits);
    assert!(app.update_modal.is_some());

    // (b) Without the badge: the fixture label goes first, then the version.
    let mut app = App::new(Some("update".into()));
    let fixture_w = cells(&format!("{title} [FIXTURE: update]")) + tabs_w;
    let title_w = cells(&title) + tabs_w;
    let at = |app: &mut App, w: usize| {
        let (_, _, frame) = render_at_version(app, u16::try_from(w).unwrap(), 20, v);
        header_of(&frame)
    };
    let header = at(&mut app, fixture_w);
    assert!(
        header.starts_with(&format!("{title} [FIXTURE: update]")),
        "{header}"
    );
    assert!(header.ends_with(tabs), "{header}");
    let header = at(&mut app, fixture_w - 1);
    assert!(
        header.starts_with(&format!("{title} ")) && !header.contains("FIXTURE"),
        "{header}"
    );
    assert!(header.ends_with(tabs), "{header}");
    let header = at(&mut app, title_w);
    assert!(header.starts_with(&format!("{title} ")), "{header}");
    assert!(header.ends_with(tabs), "{header}");
    let header = at(&mut app, title_w - 1);
    assert!(
        header.starts_with("Autobuild ") && !header.contains("alpha"),
        "{header}"
    );
    assert!(header.ends_with(tabs), "{header}");

    // (c) With the version dropped, the badge still fits right after bare `Autobuild`.
    app.available_update = Some(Arc::new(release("9.9.9", NOTES)));
    let (hits, _, frame) = render_at_version(&mut app, u16::try_from(title_w - 1).unwrap(), 20, v);
    let header = header_of(&frame);
    assert!(header.starts_with("Autobuild  ↑ 9.9.9"), "{header}");
    assert!(!header.contains("alpha"), "{header}");
    assert!(header.ends_with(tabs), "{header}");
    assert_eq!(hits.update_badge.unwrap().x, 11);
}

// ---- DM picker vs update hotkey (ADR 025) -----------------------------------------------------

#[test]
fn dm_picker_takes_u_and_ctrl_n_respects_the_update_modal() {
    // With an update available, `u` types into the open picker instead of opening the modal.
    let mut app = available_app();
    key(&mut app, "Ctrl+n");
    assert!(app.dm_picker.is_some());
    key(&mut app, "u");
    assert!(app.update_modal.is_none());
    assert_eq!(app.dm_picker.as_ref().unwrap().query, "u");

    // Picker closed on the Dashboard: `u` still opens the Update modal (regression guard).
    let mut app = available_app();
    key(&mut app, "u");
    assert!(app.update_modal.is_some());
    // Ctrl+N with the Update modal open never opens the picker.
    key(&mut app, "Ctrl+n");
    assert!(app.dm_picker.is_none());
}

#[test]
fn worker_then_pr_then_ticket_and_restart_preempts_all() {
    let mut app = available_app();
    let id = start_upgrade(&mut app);
    key(&mut app, "Esc");
    app.available_update = Some(Arc::new(release("10.0.0", "republished")));
    app.tickets
        .push(ticket("#1", "Upgrade Autobuild to 11.0.0", "ready"));
    for (number, version) in [(1, "9.0.0"), (2, "10.0.0"), (3, "10.0.0")] {
        app.mechanical_prs.push(MechanicalUpgradePr {
            id: number,
            version: version.into(),
            pr_number: Some(number as u64),
            pr_url: Some(format!("https://forge.test/{number}")),
            ..Default::default()
        });
    }
    assert_eq!(app.update_badge().unwrap().label(), "↑ Upgrading 9.9.9");
    key(&mut app, "u");
    assert_eq!(app.update_modal.as_ref().unwrap().update.version, "9.9.9");
    let rt = runtime("live", "2.0.0", Some("9.9.9"));
    app.restart_foreground = true;
    app.apply_restart_rows(Some(rt.clone()), None);
    assert_eq!(app.update_badge().unwrap().label(), "↻ Restart 9.9.9");
    app.apply_restart_rows(
        Some(rt.clone()),
        Some(request("live", RestartMode::WhenIdle)),
    );
    assert_eq!(app.update_badge(), Some(UpdateBadge::RestartPending));
    app.apply_restart_rows(Some(rt), Some(request("live", RestartMode::Now)));
    assert_eq!(app.update_badge(), Some(UpdateBadge::Restarting));
    app.apply_restart_rows(None, None);
    app.apply_update_job_result(UpdateJobDone {
        id,
        result: UpdateJobResult::MechanicalPrOpened {
            number: 4,
            url: "https://forge.test/4".into(),
            version: "9.9.9".into(),
            warning: None,
        },
    });
    assert_eq!(app.update_badge().unwrap().label(), "↑ PR #3");
    app.mechanical_prs.clear();
    assert!(matches!(
        app.update_badge(),
        Some(UpdateBadge::Upgrading { .. })
    ));
}

#[test]
fn activation_rechecks_superseding_pr_or_restart() {
    for pr in [false, true] {
        let mut app = available_app();
        key(&mut app, "u");
        if pr {
            app.mechanical_prs.push(MechanicalUpgradePr {
                pr_number: Some(1),
                ..Default::default()
            });
        } else {
            app.apply_restart_rows(Some(runtime("h", "2.0.0", Some("9.9.9"))), None);
        }
        assert_eq!(key(&mut app, "Enter"), AppAction::None);
        assert!(!app.update_jobs.busy() && !app.modal_open());
    }
}

#[test]
fn verified_hint_survives_reopening_until_probe_replacement_or_expiry() {
    for event in ["click", "expire", "replace", "confirm"] {
        let mut app = available_app();
        app.apply_restart_rows(Some(runtime("h", "2.0.0", None)), None);
        let id = start_upgrade(&mut app);
        keys(&mut app, "Esc,u");
        assert!(app.apply_update_job_result(UpdateJobDone {
            id,
            result: UpdateJobResult::BinaryUpgraded {
                version: "9.9.9".into(),
                warning: None
            }
        }));
        assert!(!app.has_unsent_draft());
        assert_eq!(app.update_badge().unwrap().label(), "↻ Restart 9.9.9");
        match event {
            "click" => {
                let AppAction::RequestRestartNow { job_id, version } = app.activate_update_badge()
                else {
                    panic!()
                };
                assert_eq!(version.as_deref(), Some("9.9.9"));
                app.apply_update_job_result(UpdateJobDone {
                    id: job_id,
                    result: UpdateJobResult::RestartRequested,
                });
                assert!(app.status_notice.unwrap().contains("9.9.9"));
            }
            "expire" => {
                app.update_jobs.hint.as_mut().unwrap().expires = Instant::now();
                assert!(app.transient_version().is_none());
            }
            "replace" => {
                app.apply_restart_rows(Some(runtime("other", "2.0.0", None)), None);
                assert!(app.transient_version().is_none());
            }
            _ => {
                app.apply_restart_rows(Some(runtime("h", "2.0.0", Some("9.9.9"))), None);
                assert!(app.update_jobs.hint.is_none());
            }
        }
    }
}

#[test]
fn manual_details_are_literal_scrollable_and_do_not_steal_focus() {
    let mut app = available_app();
    let id = start_upgrade(&mut app);
    key(&mut app, "Esc");
    app.apply_update_job_result(UpdateJobDone {
        id,
        result: UpdateJobResult::ManualRequired {
            path: format!("/opt/{}/debug/ab", "x".repeat(120)),
            reason: "**manual**".into(),
            command_hint: Some(format!(
                "brew update && brew upgrade autobuild\n{}done",
                "y".repeat(200)
            )),
        },
    });
    assert!(!app.modal_open());
    key(&mut app, "u");
    let (hits, frame) = render(&mut app, 48, 14);
    assert!(
        frame.contains("/opt/") && frame.contains("**manual**"),
        "{frame}"
    );
    assert!(hits.update_modal.unwrap().upgrade.is_none());
    keys(&mut app, "PageDown,PageDown");
    let (_, frame) = render(&mut app, 48, 14);
    assert!(frame.contains("done"), "{frame}");
    key(&mut app, "Enter");
    assert!(!app.update_jobs.busy());
}
