//! Mission Control direct messages (ADR 025, `interface.md` §2 "Direct messages").

use std::path::Path;

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

use super::*;
use crate::board::{Board, Build, TurnRun};
use crate::config::board_db_path;
use crate::fixtures::{FixtureScenario, FixtureWorkspace, fixture_fixed_now};
use crate::tui::app::{
    DashboardFocus, FeedItem, ScreenTab, parse_input_script, parse_key_sequence,
};
use crate::tui::data;
use crate::tui::data::{FeedLoadTarget, TuiChannelSummary, reply_responder_for_channel};
use crate::tui::dm::{DmGroup, DmOp, DmOpDone};

fn channel(id: &str, kind: &str, peer: Option<&str>) -> TuiChannelSummary {
    TuiChannelSummary {
        id: id.to_string(),
        kind: kind.to_string(),
        build_id: None,
        pinned_summary: None,
        peer: peer.map(str::to_string),
        archived_at: None,
    }
}

fn build(slug: &str, status: &str) -> Build {
    let mut b: Build = serde_json::from_value(serde_json::json!({
        "id": format!("bld_{slug}"), "slug": slug, "ticket_id": null, "target_branch": "main",
        "branch": format!("ab/{slug}"), "worktree_path": "/tmp/x", "status": status,
        "stage": "coding", "summary": "", "verify_status": "none", "turns_used": 0,
        "project_lead_instance_id":"director","turns_budget": 25, "created_at": "2026-12-04T00:00:00Z",
        "updated_at": "2026-12-04T00:00:00Z"
    }))
    .unwrap();
    b.status = status.to_string();
    b
}

fn app() -> App {
    let mut app = App::new(None);
    app.channels = vec![
        channel("general", "repo", None),
        channel("dm-director", "dm", Some("director")),
    ];
    app.dm_reactive_roles = vec![("feedback".into(), "Triages user feedback".into())];
    app.builds = vec![build("x", "active"), build("done", "merged")];
    app
}

fn keys(app: &mut App, seq: &str) -> AppAction {
    let mut last = AppAction::None;
    for k in parse_key_sequence(seq).unwrap() {
        last = app.handle_key(k);
    }
    last
}

fn render(app: &App, w: u16, h: u16) -> (HitRegions, String) {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    let mut hits = HitRegions::default();
    terminal
        .draw(|frame| {
            hits = ui::render(frame, app);
        })
        .unwrap();
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..h {
        for x in 0..w {
            out.push_str(buf.cell((x, y)).unwrap().symbol());
        }
        out.push('\n');
    }
    (hits, out)
}

fn click(x: u16, y: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn picker_lists_groups_filters_and_tags() {
    let mut app = app();
    app.active_turn_runs = vec![
        serde_json::from_value::<TurnRun>(serde_json::json!({
            "id": "t1", "actor": "feedback", "runner": "agy", "started_at": "2026-12-04T00:00:00Z"
        }))
        .unwrap(),
    ];
    keys(&mut app, "Ctrl+n");
    let peers: Vec<String> = app.dm_candidates().into_iter().map(|c| c.peer).collect();
    assert_eq!(
        peers,
        ["director", "feedback", "lead:x"],
        "finished builds excluded"
    );
    let c = app.dm_candidates();
    assert!(c[0].existing && !c[0].running);
    assert!(c[1].running && !c[1].existing);
    let (_, frame) = render(&app, 120, 40);
    for needle in [
        "New chat",
        "To: @",
        "REPO AGENTS",
        "BUILD LEADS",
        "● live",
        "open",
    ] {
        assert!(frame.contains(needle), "missing {needle:?}:\n{frame}");
    }
    keys(&mut app, "d,i,r,e");
    let filtered: Vec<String> = app
        .filtered_dm_candidates()
        .into_iter()
        .map(|c| c.peer)
        .collect();
    assert_eq!(filtered, ["director"]);
    let (_, frame) = render(&app, 120, 40);
    assert!(!frame.contains("BUILD LEADS"), "{frame}");
    keys(&mut app, "Esc");
    assert!(app.dm_picker.is_none());
}

#[test]
fn picker_keys_move_the_selection_and_enter_opens() {
    let mut app = app();
    keys(&mut app, "Ctrl+n");
    // Ctrl+N inside the open picker moves the selection; it never reopens or resets it.
    keys(&mut app, "Ctrl+n");
    assert_eq!(app.dm_picker.as_ref().unwrap().selected, 1);
    keys(&mut app, "Down,Tab");
    assert_eq!(
        app.dm_picker.as_ref().unwrap().selected,
        2,
        "clamped to the last row"
    );
    keys(&mut app, "Ctrl+p,Up");
    assert_eq!(app.dm_picker.as_ref().unwrap().selected, 0);
    let shifted = KeyEvent::new(
        KeyCode::Char('P'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    keys(&mut app, "Down");
    app.handle_key(shifted);
    assert_eq!(app.dm_picker.as_ref().unwrap().selected, 0);
    keys(&mut app, "Down");
    let action = keys(&mut app, "Enter");
    assert!(
        matches!(&action, AppAction::OpenDm { peer } if peer == "feedback"),
        "{action:?}"
    );
    assert!(app.dm_picker.is_none());
}

#[test]
fn n_opens_the_picker_only_from_the_channels_list() {
    let mut app = app();
    assert!(!app.tickets_open);
    app.dashboard_focus = DashboardFocus::List;
    keys(&mut app, "n");
    assert!(app.dm_picker.is_some());
    keys(&mut app, "Esc");
    app.dashboard_focus = DashboardFocus::Channel;
    keys(&mut app, "n");
    assert!(app.dm_picker.is_none(), "`n` types in the channel composer");
    // Ctrl+N opens it from inside a composer too.
    keys(&mut app, "Ctrl+n");
    assert!(app.dm_picker.is_some());
    assert!(app.modal_open(), "the picker counts as an overlay modal");
}

#[test]
fn sidebar_shows_direct_section_and_mouse_opens_and_cancels() {
    let mut app = app();
    let (hits, frame) = render(&app, 120, 40);
    assert!(frame.contains(" CHATS"), "{frame}");
    assert!(frame.contains("○ @director"), "{frame}");
    assert!(frame.contains("+ New "), "{frame}");
    assert!(frame.contains("^N"), "{frame}");
    let button = hits.new_dm_button.unwrap();
    app.handle_mouse(click(button.x + 2, button.y), &hits);
    assert!(app.dm_picker.is_some());
    let (hits, _) = render(&app, 120, 40);
    let (row, idx) = hits.dm_picker.rows[0];
    assert_eq!(idx, 0);
    let action = app.handle_mouse(click(row.x + 3, row.y), &hits);
    assert!(matches!(&action, AppAction::OpenDm { peer } if peer == "director"));
    app.open_dm_picker();
    let (hits, _) = render(&app, 120, 40);
    let area = hits.dm_picker.area.unwrap();
    app.handle_mouse(click(area.x.saturating_sub(1), area.y), &hits);
    assert!(app.dm_picker.is_none(), "a click outside cancels");
}

#[test]
fn visible_dms_hide_peerless_rows_and_read_only_dms_unless_selected() {
    let mut app = app();
    app.channels.push(channel("dm-ghost", "dm", None));
    app.channels
        .push(channel("dm-lead-done", "dm", Some("lead:done")));
    app.channels
        .push(channel("dm-lead-x", "dm", Some("lead:x")));
    let ids =
        |app: &App| -> Vec<String> { app.visible_dms().iter().map(|c| c.id.clone()).collect() };
    assert_eq!(ids(&app), ["dm-director", "dm-lead-x"]);
    assert!(!app.visible_channels().iter().any(|c| c.kind == "dm"));
    // Sticky only while selected in the open Channels tab.
    app.focus_dm_channel("dm-lead-done", "lead:done");
    assert!(!app.tickets_open);
    assert_eq!(ids(&app), ["dm-director", "dm-lead-done", "dm-lead-x"]);
    keys(&mut app, "Esc,2");
    assert!(app.tickets_open);
    assert_eq!(ids(&app), ["dm-director", "dm-lead-x"]);
    // A peerless row is never shown, even when selected.
    app.focus_dm_channel("dm-ghost", "ghost");
    app.channels
        .iter_mut()
        .find(|c| c.id == "dm-ghost")
        .unwrap()
        .peer = None;
    assert!(!ids(&app).contains(&"dm-ghost".to_string()));
}

#[test]
fn finish_dm_op_always_clears_pending_and_reports_errors() {
    let mut app = app();
    let open = |p: &str| DmOp::Open(p.to_string());
    assert!(app.begin_dm_op(open("director")));
    assert!(
        !app.begin_dm_op(open("feedback")),
        "a second op is ignored while one is pending"
    );
    assert!(app.finish_dm_op(DmOpDone {
        op: open("director"),
        result: Ok(("director".into(), "dm-director".into())),
    }));
    assert!(app.dm_op_pending.is_none());
    assert_eq!(app.active_tab(), ScreenTab::Dashboard);
    assert_eq!(
        app.selected_feed,
        FeedLoadTarget::Channel("dm-director".into())
    );
    assert!(app.is_feed_channel_composer_active());

    assert!(app.begin_dm_op(open("lead:x")));
    assert!(!app.finish_dm_op(DmOpDone {
        op: open("lead:x"),
        result: Err(anyhow::anyhow!("build ended")),
    }));
    assert!(app.dm_op_pending.is_none());
    let toast = format!("{:?}", app.toast);
    assert!(
        toast.contains("Could not open a chat with @lead:x: build ended"),
        "{toast}"
    );
    assert!(app.begin_dm_op(open("lead:x")), "the user can retry");
}

#[test]
fn reply_indicator_follows_the_dm_peer() {
    let none = Default::default();
    let r =
        reply_responder_for_channel(None, "dm-director", Some("director"), None, &none).unwrap();
    assert_eq!(
        (r.actor.as_str(), r.label.as_str()),
        ("director", "director")
    );
    let r = reply_responder_for_channel(None, "dm-lead-x", Some("lead:x"), None, &none).unwrap();
    assert_eq!((r.actor.as_str(), r.label.as_str()), ("lead:x", "lead"));
    let r =
        reply_responder_for_channel(None, "dm-feedback", Some("feedback"), None, &none).unwrap();
    assert_eq!(r.actor, "feedback");

    let mut app = app();
    app.focus_dm_channel("dm-director", "director");
    app.loaded_channel_id = Some("dm-director".into());
    app.loaded_channel_reply_state = crate::tui::data::ChannelReplyState::Queued;
    let (_, frame) = render(&app, 120, 40);
    assert!(frame.contains("┌ @director ─"), "{frame}");
    assert!(frame.contains("waiting for director"), "{frame}");
}

// ---- Headless, against the showcase fixture ---------------------------------------------------

fn showcase() -> FixtureWorkspace {
    FixtureWorkspace::create_at(FixtureScenario::Showcase, false, fixture_fixed_now()).unwrap()
}

fn headless(root: &Path, script: &str) -> (App, String) {
    let events = parse_input_script(script).unwrap();
    let (app, buf) = render_headless(
        root,
        140,
        40,
        &events,
        Some("showcase"),
        Some(fixture_fixed_now()),
    )
    .unwrap();
    let mut out = String::new();
    for y in 0..40 {
        for x in 0..140 {
            out.push_str(buf.cell((x, y)).unwrap().symbol());
        }
        out.push('\n');
    }
    (app, out)
}

#[test]
fn headless_open_of_an_existing_dm_loads_its_messages() {
    let ws = showcase();
    let (app, frame) = headless(ws.repo_root(), "Ctrl+n,d,i,r,e,Enter");
    assert!(frame.contains("┌ @director ─"), "{frame}");
    assert!(app.is_feed_channel_composer_active());
    assert_eq!(app.loaded_channel_id.as_deref(), Some("dm-director"));
    assert!(frame.contains("Only the T-6 merge window"), "{frame}");
    assert!(
        !frame.contains("PASSIVE"),
        "no stale #general messages:\n{frame}"
    );
}

#[test]
fn headless_open_of_a_new_dm_is_local_empty_and_read_only() {
    let ws = showcase();
    let db = board_db_path(ws.repo_root());
    assert!(
        Board::open(&db)
            .unwrap()
            .get_channel("dm-feedback")
            .unwrap()
            .is_none()
    );
    // Open `#general` first, so stale messages would show if the feed were not reset.
    let (app, frame) = headless(ws.repo_root(), "Ctrl+n,f,e,e,d,Enter");
    assert!(frame.contains("┌ @feedback ─"), "{frame}");
    assert!(
        app.channels.iter().any(|c| c.id == "dm-feedback"
            && c.kind == "dm"
            && c.peer.as_deref() == Some("feedback"))
    );
    assert_eq!(app.loaded_channel_id.as_deref(), Some("dm-feedback"));
    assert!(app.loaded_channel_messages.is_empty());
    assert!(!frame.contains("PASSIVE"), "{frame}");
    assert!(
        Board::open(&db)
            .unwrap()
            .get_channel("dm-feedback")
            .unwrap()
            .is_none(),
        "headless mode never writes to the Board"
    );
}

#[test]
fn enabling_a_reactive_role_refreshes_the_picker() {
    let ws = showcase();
    let mut loader = data::TuiDataLoader::new(ws.repo_root().to_path_buf());
    let mut app = App::new(None);
    app.apply_snapshot(loader.load_full(None).unwrap());
    assert!(!app.dm_reactive_roles.iter().any(|(n, _)| n == "scout"));
    let cfg = ws.repo_root().join("autobuild.toml");
    let mut toml = std::fs::read_to_string(&cfg).unwrap();
    toml.push_str("\n[roles.scout]\nkind = \"reactive\"\nprompt = \"Scout.\"\ndescription = \"Finds things\"\n");
    std::fs::write(&cfg, toml).unwrap();
    match loader.poll_updates(None).unwrap() {
        data::TuiPollUpdate::Full(snap) => app.apply_snapshot(*snap),
        _ => panic!("a role change must reload"),
    }
    assert!(
        app.dm_candidates()
            .iter()
            .any(|c| c.peer == "scout" && c.detail == "Finds things")
    );
}

// ---- Chat agents (ADR 027 §5) -----------------------------------------------------------------

const CHAT_CONFIG: &str = r#"
[director]
runner = "claude"

[director.fallback]
runner = "claude"
model = "claude-opus-5-5"

[roles.default]
runner = "agy"
model = "gemini-4-neon-high"

[roles.plan-reviewer]
runner = "codex"
"#;

fn chat_app() -> App {
    let config =
        crate::config::Config::from_toml_bytes(CHAT_CONFIG.as_bytes(), Path::new("autobuild.toml"))
            .unwrap();
    let mut app = app();
    app.dm_harnesses = data::dm_harnesses(&config, &data::HarnessProbe::AllBuiltIn);
    app
}

/// `chat_app()` with chat agents `claude-1` and `codex-1` and their DMs after `#dm-director`.
fn app_with_chats() -> App {
    let mut app = chat_app();
    for (peer, runner) in [("claude-1", "claude"), ("codex-1", "codex")] {
        app.channels
            .push(channel(&format!("dm-{peer}"), "dm", Some(peer)));
        app.chat_agents.insert(peer.into(), (runner.into(), None));
    }
    app
}

#[test]
fn picker_offers_new_agent_harness_rows_between_repo_agents_and_leads() {
    let mut app = chat_app();
    keys(&mut app, "Ctrl+n");
    let rows: Vec<(String, DmGroup)> = app
        .dm_candidates()
        .into_iter()
        .map(|c| (c.peer, c.group))
        .collect();
    assert_eq!(
        rows,
        [
            ("director".to_string(), DmGroup::Repo),
            ("feedback".into(), DmGroup::Repo),
            ("claude".into(), DmGroup::Agent),
            ("codex".into(), DmGroup::Agent),
            ("agy".into(), DmGroup::Agent),
            ("lead:x".into(), DmGroup::Lead),
        ]
    );
    let (_, frame) = render(&app, 120, 40);
    for needle in [
        "NEW AGENT",
        "+ Claude Code",
        "+ Codex",
        "+ Antigravity",
        "model ›",
        "enter open",
    ] {
        assert!(frame.contains(needle), "missing {needle:?}:\n{frame}");
    }
    // The query matches the harness's product label.
    keys(&mut app, "a,n,t,i");
    let filtered: Vec<String> = app
        .filtered_dm_candidates()
        .into_iter()
        .map(|c| c.peer)
        .collect();
    assert_eq!(filtered, ["agy"]);
}

#[test]
fn model_step_lists_the_default_configured_and_custom_models() {
    let mut app = chat_app();
    keys(&mut app, "Ctrl+n,c,l,a,Enter");
    let step = app.dm_picker.as_ref().unwrap().model_step.as_ref().unwrap();
    assert_eq!(
        (step.runner.as_str(), step.label.as_str()),
        ("claude", "Claude Code")
    );
    let opts: Vec<(Option<String>, String)> = app
        .model_options()
        .into_iter()
        .map(|o| (o.model, o.detail))
        .collect();
    assert_eq!(
        opts,
        [
            (None, "claude's own default".to_string()),
            (
                Some("claude-opus-5-5".into()),
                "used by director.fallback".into()
            ),
        ]
    );
    let (_, frame) = render(&app, 120, 40);
    for needle in [
        "New chat · Claude Code",
        "Model:",
        "MODEL",
        "default",
        "claude-opus-5-5",
        "esc back",
    ] {
        assert!(frame.contains(needle), "missing {needle:?}:\n{frame}");
    }
    // A typed model that is not configured is offered as a custom model.
    keys(&mut app, "s,o,n");
    let opts: Vec<(Option<String>, String)> = app
        .model_options()
        .into_iter()
        .map(|o| (o.model, o.detail))
        .collect();
    assert_eq!(opts, [(Some("son".into()), "custom model".to_string())]);
    let action = keys(&mut app, "Enter");
    assert!(
        matches!(&action, AppAction::NewChat { runner, model }
            if runner == "claude" && model.as_deref() == Some("son")),
        "{action:?}"
    );
    assert!(app.dm_picker.is_none());
}

#[test]
fn codex_model_step_never_offers_the_roles_default_model_of_another_runner() {
    let mut app = chat_app();
    keys(&mut app, "Ctrl+n,c,o,d,e,x,Enter");
    let models: Vec<Option<String>> = app.model_options().into_iter().map(|o| o.model).collect();
    assert_eq!(
        models,
        [None],
        "plan-reviewer is codex without its own model"
    );
    // The agy step does offer it, as `[roles.default]`'s own model.
    keys(&mut app, "Esc");
    assert!(
        app.dm_picker
            .as_ref()
            .is_some_and(|p| p.model_step.is_none()),
        "Esc steps back to the agent list"
    );
    keys(&mut app, "Esc,Ctrl+n,a,g,y,Enter");
    let opts: Vec<(Option<String>, String)> = app
        .model_options()
        .into_iter()
        .map(|o| (o.model, o.detail))
        .collect();
    assert_eq!(
        opts[1],
        (
            Some("gemini-4-neon-high".into()),
            "used by roles.default".to_string()
        )
    );
    keys(&mut app, "Esc,Esc");
    assert!(app.dm_picker.is_none());
}

#[test]
fn enter_on_the_default_model_starts_a_chat_on_the_harness_default() {
    let mut app = chat_app();
    let action = keys(&mut app, "Ctrl+n,c,l,a,Enter,Enter");
    assert!(
        matches!(&action, AppAction::NewChat { runner, model: None } if runner == "claude"),
        "{action:?}"
    );
    // On success the new chat is focused with its composer and titled with its model.
    assert!(app.begin_dm_op(DmOp::New {
        runner: "claude".into(),
        model: None,
    }));
    assert!(app.finish_dm_op(DmOpDone {
        op: DmOp::New {
            runner: "claude".into(),
            model: None,
        },
        result: Ok(("claude-1".into(), "dm-claude-1".into())),
    }));
    assert!(app.is_feed_channel_composer_active());
    let (_, frame) = render(&app, 120, 40);
    assert!(frame.contains("@claude-1 · claude default"), "{frame}");
    assert!(frame.contains("Ctrl-X: archive"), "{frame}");
}

#[test]
fn x_archives_the_selected_chat_and_moves_to_the_next_then_previous_then_general() {
    let ids =
        |app: &App| -> Vec<String> { app.visible_dms().iter().map(|c| c.id.clone()).collect() };
    let mut app = app_with_chats();
    app.focus_dm_channel("dm-claude-1", "claude-1");
    app.dashboard_focus = DashboardFocus::List;
    let (_, frame) = render(&app, 120, 40);
    assert!(frame.contains("x archive"), "{frame}");
    let action = keys(&mut app, "x");
    assert!(
        matches!(&action, AppAction::ArchiveDm { peer } if peer == "claude-1"),
        "{action:?}"
    );
    assert_eq!(ids(&app), ["dm-director", "dm-codex-1"], "hidden at once");
    assert_eq!(
        app.selected_feed,
        FeedLoadTarget::Channel("dm-codex-1".into()),
        "next"
    );
    assert!(app.begin_dm_op(DmOp::Archive {
        peer: "claude-1".into(),
        id: "dm-claude-1".into(),
    }));

    // While that archive is pending, `x` does nothing and the chat stays visible.
    let action = keys(&mut app, "x");
    assert!(matches!(action, AppAction::None), "{action:?}");
    assert!(ids(&app).contains(&"dm-codex-1".to_string()));
    assert!(format!("{:?}", app.toast).contains("busy"));
    assert!(app.finish_dm_op(DmOpDone {
        op: DmOp::Archive {
            peer: "claude-1".into(),
            id: "dm-claude-1".into(),
        },
        result: Ok(("claude-1".into(), "dm-claude-1".into())),
    }));
    assert_eq!(ids(&app), ["dm-director", "dm-codex-1"], "stays archived");

    // The last chat moves to the previous one; the only chat moves to `#general`.
    keys(&mut app, "x");
    assert_eq!(
        app.selected_feed,
        FeedLoadTarget::Channel("dm-director".into()),
        "previous"
    );
    app.dm_archive_pending.clear();
    app.channels.retain(|c| c.id != "dm-codex-1");
    keys(&mut app, "x");
    assert_eq!(app.selected_feed, FeedLoadTarget::Channel("general".into()));
    assert_eq!(app.dashboard_focus, DashboardFocus::List);
}

#[test]
fn ctrl_x_archives_from_the_composer_and_a_failed_archive_unhides_the_chat() {
    let mut app = app_with_chats();
    app.focus_dm_channel("dm-codex-1", "codex-1");
    assert!(app.is_feed_channel_composer_active());
    let action = keys(&mut app, "Ctrl+x");
    assert!(
        matches!(&action, AppAction::ArchiveDm { peer } if peer == "codex-1"),
        "{action:?}"
    );
    assert_eq!(
        app.selected_feed,
        FeedLoadTarget::Channel("dm-claude-1".into())
    );
    let op = DmOp::Archive {
        peer: "codex-1".into(),
        id: "dm-codex-1".into(),
    };
    assert!(app.begin_dm_op(op.clone()));
    assert!(!app.finish_dm_op(DmOpDone {
        op,
        result: Err(anyhow::anyhow!("board locked")),
    }));
    assert!(app.visible_dms().iter().any(|c| c.id == "dm-codex-1"));
    assert!(format!("{:?}", app.toast).contains("Could not archive the chat with @codex-1"));
    // Ctrl+X on a non-DM channel does nothing.
    app.focus_dm_channel("general", "");
    let _ = app.select_feed_item(&FeedItem::Channel("general".into()));
    assert!(matches!(keys(&mut app, "Ctrl+x"), AppAction::None));
}

#[test]
fn close_buttons_archive_the_selected_and_the_hovered_chat() {
    let mut app = app_with_chats();
    app.focus_dm_channel("dm-director", "director");
    app.dashboard_focus = DashboardFocus::List;
    app.hovered_feed_item = Some(FeedItem::Channel("dm-codex-1".into()));
    let (hits, frame) = render(&app, 120, 40);
    assert!(frame.contains('×'), "{frame}");
    let ids: Vec<&str> = hits
        .dm_close_buttons
        .iter()
        .map(|(_, id)| id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["dm-director", "dm-codex-1"],
        "selected and hovered rows only"
    );
    // A hovered, unselected chat is archived without moving the selection.
    let (rect, _) = hits.dm_close_buttons[1].clone();
    let action = app.handle_mouse(click(rect.x + 1, rect.y), &hits);
    assert!(
        matches!(&action, AppAction::ArchiveDm { peer } if peer == "codex-1"),
        "{action:?}"
    );
    assert_eq!(
        app.selected_feed,
        FeedLoadTarget::Channel("dm-director".into())
    );
    app.dm_archive_pending.clear();
    let (rect, _) = hits.dm_close_buttons[0].clone();
    let action = app.handle_mouse(click(rect.x + 1, rect.y), &hits);
    assert!(
        matches!(&action, AppAction::ArchiveDm { peer } if peer == "director"),
        "{action:?}"
    );
    assert_eq!(
        app.selected_feed,
        FeedLoadTarget::Channel("dm-claude-1".into())
    );
}

#[test]
fn archived_chats_are_hidden_and_an_archived_director_chat_is_tagged_open() {
    let mut app = app_with_chats();
    for c in app.channels.iter_mut() {
        if c.id == "dm-director" || c.id == "dm-claude-1" {
            c.archived_at = Some("2026-12-04T00:00:00Z".into());
        }
    }
    let ids: Vec<String> = app.visible_dms().iter().map(|c| c.id.clone()).collect();
    assert_eq!(ids, ["dm-codex-1"]);
    keys(&mut app, "Ctrl+n");
    let director = app
        .dm_candidates()
        .into_iter()
        .find(|c| c.peer == "director")
        .unwrap();
    assert!(director.existing, "reopening it unarchives the chat");
    assert!(
        !app.dm_candidates().iter().any(|c| c.peer == "claude-1"),
        "chat agents are never listed: archives of them are final"
    );
}

#[test]
fn agents_pane_and_chats_show_a_running_chat_agent() {
    let mut app = app_with_chats();
    let turn = serde_json::from_value::<TurnRun>(serde_json::json!({
        "id": "t1", "actor": "claude-1", "runner": "claude", "started_at": "2026-12-04T00:00:00Z"
    }))
    .unwrap();
    app.active_turn_runs = vec![turn.clone()];
    app.channel_turns.insert("dm-claude-1".into(), vec![turn]);
    let (_, frame) = render(&app, 120, 40);
    let row = frame
        .lines()
        .find(|l| l.contains("│  @claude-1"))
        .unwrap_or_else(|| panic!("no Agents row for the chat:\n{frame}"));
    assert!(
        row.contains("● claude-1"),
        "the running chat agent shows on its Agents row:\n{frame}"
    );
    let chats = frame.find(" CHATS").expect("CHATS section");
    assert!(
        frame[chats..].contains("● @claude-1"),
        "the running chat agent's chat carries a running dot:\n{frame}"
    );
}

#[test]
fn headless_new_chat_is_local_and_never_writes_the_board() {
    let ws = showcase();
    let (app, frame) = headless(ws.repo_root(), "Ctrl+n,c,o,d,e,x,Enter,Enter");
    assert!(frame.contains("@codex-1 · codex default"), "{frame}");
    assert!(app.is_feed_channel_composer_active());
    assert_eq!(app.loaded_channel_id.as_deref(), Some("dm-codex-1"));
    assert!(app.loaded_channel_messages.is_empty());
    let board = Board::open(&board_db_path(ws.repo_root())).unwrap();
    assert!(board.list_chat_agents().unwrap().is_empty());
    assert!(board.get_channel("dm-codex-1").unwrap().is_none());
}

#[test]
fn headless_archive_hides_the_chat_and_shows_the_next_channel() {
    let ws = showcase();
    let (app, frame) = headless(ws.repo_root(), "Ctrl+n,d,i,r,e,Enter,Ctrl+x");
    assert!(!frame.contains("@director ─"), "{frame}");
    assert!(
        !frame.contains("Only the T-6 merge window"),
        "none of the archived chat's messages:\n{frame}"
    );
    assert_ne!(app.loaded_channel_id.as_deref(), Some("dm-director"));
    assert_eq!(
        app.selected_feed,
        FeedLoadTarget::Channel(app.loaded_channel_id.clone().unwrap())
    );
    assert!(!app.visible_dms().iter().any(|c| c.id == "dm-director"));
    let board = Board::open(&board_db_path(ws.repo_root())).unwrap();
    assert!(
        board
            .get_channel("dm-director")
            .unwrap()
            .unwrap()
            .archived_at
            .is_none(),
        "headless mode never writes to the Board"
    );
}

#[test]
fn inspection_tracks_instance_across_refresh_and_defers_restarts() {
    let mut app = app();
    app.dashboard_focus = DashboardFocus::Agents;
    app.inspection.agents = vec![
        serde_json::json!({"instance_id":"fixed","address":"helper:one","role":"helper"}),
        serde_json::json!({"instance_id":"other","address":"helper:two","role":"helper"}),
    ];
    app.handle_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT));
    assert!(app.modal_open() && app.has_unsent_draft());
    keys(&mut app, "Down,Enter,Ctrl+n,u");
    assert!(app.dm_picker.is_none());
    let mut rows = app.inspection.clone();
    rows.agents.reverse();
    rows.agents[0]["address"] = serde_json::json!("helper:renamed");
    app.refresh_inspection(rows.clone());
    assert!(render(&app, 80, 24).1.contains("@helper:renamed"));
    rows.agents.remove(0);
    app.refresh_inspection(rows);
    assert!(!app.modal_open());
    app.inspection.builds = vec![serde_json::json!({"id":"b","changes":[]})];
    app.handle_key(KeyEvent::new(KeyCode::Char('I'), KeyModifiers::SHIFT));
    assert!(app.modal_open());
    keys(&mut app, "Esc,i,A,I");
    assert!(!app.modal_open());
}

#[test]
fn picker_page_down_does_not_scroll_agent_details() {
    let mut app = app();
    app.dashboard_focus = DashboardFocus::Agents;
    app.inspection.agents = vec![serde_json::json!({"instance_id":"fixed","address":"helper:one"})];
    app.inspection
        .conversations
        .insert("fixed".into(), "history\n".repeat(40));
    keys(&mut app, "A,PageDown,Enter");
    assert!(render(&app, 80, 24).1.contains("@helper:one"));
    keys(&mut app, "PageDown");
    assert!(!render(&app, 80, 24).1.contains("@helper:one"));
}

#[test]
fn inspect_scroll_reaches_wrapped_tail() {
    let mut app = app();
    app.dashboard_focus = DashboardFocus::Agents;
    app.inspection.agents = vec![serde_json::json!({"instance_id":"fixed","address":"helper:one"})];
    // Each line fits the outer width but wraps once inside the border.
    let history = format!("{}\n", "x".repeat(79)).repeat(16);
    app.inspection
        .conversations
        .insert("fixed".into(), format!("{history}END"));
    keys(&mut app, "A,Enter");
    let top = render(&app, 80, 24).1;
    assert!(!top.contains("END"));

    for _ in 0..10 {
        keys(&mut app, "PageDown");
    }
    let bottom = render(&app, 80, 24).1;
    let rows: Vec<_> = bottom.lines().collect();
    assert_eq!(rows[22], format!("│{:<78}│", "END"));
    assert_eq!(rows[21], format!("│{:<78}│", "x"));
    keys(&mut app, "PageDown");
    assert_eq!(render(&app, 80, 24).1, bottom);
    keys(&mut app, "Home");
    assert_eq!(render(&app, 80, 24).1, top);
}
