//! Mission Control direct messages (ADR 025, `interface.md` §2 "Direct messages").

use std::path::Path;

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

use super::*;
use crate::board::{Board, Build, TurnRun};
use crate::config::board_db_path;
use crate::fixtures::{FixtureScenario, FixtureWorkspace, fixture_fixed_now};
use crate::tui::app::{ChannelsFocus, ScreenTab, parse_input_script, parse_key_sequence};
use crate::tui::data::{FeedLoadTarget, TuiChannelSummary, reply_responder_for_channel};
use crate::tui::dm::DmOpenDone;

fn channel(id: &str, kind: &str, peer: Option<&str>) -> TuiChannelSummary {
    TuiChannelSummary {
        id: id.to_string(),
        kind: kind.to_string(),
        build_id: None,
        pinned_summary: None,
        peer: peer.map(str::to_string),
    }
}

fn build(slug: &str, status: &str) -> Build {
    let mut b: Build = serde_json::from_value(serde_json::json!({
        "id": format!("bld_{slug}"), "slug": slug, "ticket_id": null, "target_branch": "main",
        "branch": format!("ab/{slug}"), "worktree_path": "/tmp/x", "status": status,
        "stage": "coding", "summary": "", "verify_status": "none", "turns_used": 0,
        "turns_budget": 25, "created_at": "2026-12-04T00:00:00Z",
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
        "New message",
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
    keys(&mut app, "3");
    assert!(app.channels_open);
    app.channels_focus = ChannelsFocus::List;
    keys(&mut app, "n");
    assert!(app.dm_picker.is_some());
    keys(&mut app, "Esc");
    app.channels_focus = ChannelsFocus::View;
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
    keys(&mut app, "3");
    let (hits, frame) = render(&app, 120, 40);
    assert!(frame.contains(" DIRECT"), "{frame}");
    assert!(frame.contains("○ @director"), "{frame}");
    assert!(frame.contains("+ New message"), "{frame}");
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
    assert!(app.channels_open);
    assert_eq!(ids(&app), ["dm-director", "dm-lead-done", "dm-lead-x"]);
    keys(&mut app, "Esc,1");
    assert!(!app.channels_open);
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
fn finish_dm_open_always_clears_pending_and_reports_errors() {
    let mut app = app();
    assert!(app.begin_dm_open("director"));
    assert!(
        !app.begin_dm_open("feedback"),
        "a second open is ignored while one is pending"
    );
    assert!(app.finish_dm_open(DmOpenDone {
        peer: "director".into(),
        result: Ok("dm-director".into()),
    }));
    assert!(app.dm_open_pending.is_none());
    assert_eq!(app.active_tab(), ScreenTab::Channels);
    assert_eq!(
        app.selected_feed,
        FeedLoadTarget::Channel("dm-director".into())
    );
    assert!(app.is_feed_channel_composer_active());

    assert!(app.begin_dm_open("lead:x"));
    assert!(!app.finish_dm_open(DmOpenDone {
        peer: "lead:x".into(),
        result: Err(anyhow::anyhow!("build ended")),
    }));
    assert!(app.dm_open_pending.is_none());
    let toast = format!("{:?}", app.toast);
    assert!(
        toast.contains("Could not open a DM with @lead:x: build ended"),
        "{toast}"
    );
    assert!(app.begin_dm_open("lead:x"), "the user can retry");
}

#[test]
fn reply_indicator_follows_the_dm_peer() {
    let none = Default::default();
    let r = reply_responder_for_channel("dm-director", Some("director"), &none).unwrap();
    assert_eq!(
        (r.actor.as_str(), r.label.as_str()),
        ("director", "director")
    );
    let r = reply_responder_for_channel("dm-lead-x", Some("lead:x"), &none).unwrap();
    assert_eq!((r.actor.as_str(), r.label.as_str()), ("lead:x", "lead"));
    let r = reply_responder_for_channel("dm-feedback", Some("feedback"), &none).unwrap();
    assert_eq!(r.actor, "feedback");

    let mut app = app();
    app.focus_dm_channel("dm-director", "director");
    app.loaded_channel_id = Some("dm-director".into());
    app.loaded_channel_reply_state = crate::tui::data::ChannelReplyState::Queued;
    let (_, frame) = render(&app, 120, 40);
    assert!(frame.contains("@director · direct message"), "{frame}");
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
    assert!(frame.contains("@director · direct message"), "{frame}");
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
    let (app, frame) = headless(ws.repo_root(), "3,Ctrl+n,f,e,e,d,Enter");
    assert!(frame.contains("@feedback · direct message"), "{frame}");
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
