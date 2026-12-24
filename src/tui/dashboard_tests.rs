//! Single-screen Dashboard acceptance (ADR 029, `interface.md` §2 "Dashboard"): the Agents
//! pane over the channel list and the selected channel, at the fixed showcase clock.

use std::path::Path;

use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use super::*;
use crate::fixtures::{FixtureScenario, FixtureWorkspace, fixture_fixed_now};
use crate::tui::app::{DashboardFocus, parse_input_script, parse_key_sequence};
use crate::tui::data::FeedLoadTarget;

const AGENTS_FOOTER: &str =
    "↑/↓: zoom  ←/→: scroll  click: open channel  i: message  Tab: channels  Esc: tabs  q: quit";
const LIST_FOOTER: &str = "Tab: pane  Esc: tabs  q: quit";
const COMPOSER_FOOTER: &str =
    "Enter: send  Shift+Enter: newline  Tab: agents  Esc: tabs  Ctrl-U: clear";
const TABS_FOOTER: &str = "←/→: switch tab  Tab/Enter: focus pane  1-2: jump  q: quit";

fn showcase() -> FixtureWorkspace {
    FixtureWorkspace::create_at(FixtureScenario::Showcase, false, fixture_fixed_now()).unwrap()
}

fn buffer_lines(buf: &ratatui::buffer::Buffer) -> Vec<String> {
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf.cell((x, y)).unwrap().symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

/// Replays `script` headlessly at 160x50 and returns the final app and frame lines.
fn headless(root: &Path, script: &str) -> (App, Vec<String>) {
    let events = if script.is_empty() {
        Vec::new()
    } else {
        parse_input_script(script).unwrap()
    };
    let (app, buf) = render_headless(
        root,
        160,
        50,
        &events,
        Some("showcase"),
        Some(fixture_fixed_now()),
    )
    .unwrap();
    (app, buffer_lines(&buf))
}

/// The Agents box: lines from `┌ Agents` to its closing border.
fn agents_box(lines: &[String]) -> Vec<String> {
    let start = lines
        .iter()
        .position(|l| l.starts_with("┌ Agents "))
        .unwrap_or_else(|| panic!("no Agents pane:\n{}", lines.join("\n")));
    lines[start..]
        .iter()
        .take_while(|l| !l.starts_with('└'))
        .cloned()
        .collect()
}

/// Row index in the Agents box whose CHANNEL cell is exactly `label`.
fn row_of(agents: &[String], label: &str) -> Option<usize> {
    agents.iter().position(|l| {
        l.trim_start_matches('│')
            .trim_start()
            .split("  ")
            .next()
            .is_some_and(|cell| cell.trim() == label)
    })
}

/// A live showcase app at the fixed clock, drawn once at 160x50, with its hit regions.
fn live_app(root: &Path) -> (App, TuiDataLoader, Terminal<TestBackend>, HitRegions) {
    let mut loader = TuiDataLoader::new(root.to_path_buf());
    let mut app = App::new(Some("showcase".to_string()));
    app.set_fixed_now(Some(fixture_fixed_now()));
    app.apply_snapshot(loader.load_full(app.active_feed_load_target()).unwrap());
    let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
    let hits = draw(&mut terminal, &mut app);
    (app, loader, terminal, hits)
}

fn draw(terminal: &mut Terminal<TestBackend>, app: &mut App) -> HitRegions {
    let mut hits = HitRegions::default();
    terminal
        .draw(|frame| {
            hits = ui::render(frame, app);
        })
        .unwrap();
    app.sync_layout_metrics(&hits);
    hits
}

fn click(app: &mut App, hits: &HitRegions, column: u16, row: u16) -> AppAction {
    app.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        },
        hits,
    )
}

fn agents_row_y(hits: &HitRegions, channel_id: &str) -> u16 {
    hits.agents_rows
        .iter()
        .find(|(_, cid)| cid == channel_id)
        .map(|(y, _)| *y)
        .unwrap_or_else(|| panic!("no Agents row for {channel_id}: {:?}", hits.agents_rows))
}

#[test]
fn default_frame_is_one_screen_of_agents_channels_and_general() {
    let ws = showcase();
    let (app, lines) = headless(ws.repo_root(), "");
    let frame = lines.join("\n");

    // Two tabs only.
    assert!(lines[0].ends_with("Dashboard   Tickets"), "{}", lines[0]);
    assert!(!lines[0].contains("Channels"), "{}", lines[0]);

    // Agents pane: ticket rows first, then repo channels and chats in order; `#escalations`
    // has no activity in the default 15m window.
    let agents = agents_box(&lines);
    assert!(agents[1].contains("CHANNEL") && agents[1].contains("STATUS"));
    let tickets = row_of(&agents, "#t-103-webhook-retry-backoff").expect("ticket row");
    let order: Vec<usize> = [
        "#general",
        "#intake",
        "#merges",
        "#user-feedback",
        "@director",
    ]
    .iter()
    .map(|l| row_of(&agents, l).unwrap_or_else(|| panic!("no {l} row:\n{frame}")))
    .collect();
    assert!(tickets < order[0], "{frame}");
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{frame}");
    assert!(row_of(&agents, "#escalations").is_none(), "{frame}");

    // Channel list: CHANNELS and CHATS, no AGENTS list.
    assert!(frame.contains("│ CHANNELS"), "{frame}");
    assert!(frame.contains("│ CHATS"), "{frame}");
    assert!(!frame.contains(" AGENTS "), "{frame}");

    // `#general` is the selected channel, with its Pinned briefing.
    assert!(frame.contains("┌ #general "), "{frame}");
    assert!(frame.contains("Pinned · 12:00"), "{frame}");
    assert!(frame.contains("NEEDS YOUR INPUT"), "{frame}");
    assert_eq!(app.selected_feed, FeedLoadTarget::Channel("general".into()));

    // The Agents pane starts focused.
    assert_eq!(app.dashboard_focus, DashboardFocus::Agents);
    assert_eq!(lines.last().unwrap().trim_end(), AGENTS_FOOTER);
}

#[test]
fn zooming_out_widens_the_window_and_brings_back_older_channels() {
    let ws = showcase();
    let (_, lines) = headless(ws.repo_root(), "Down,Down");
    let agents = agents_box(&lines);
    assert!(agents[1].contains("-1h"), "{}", agents[1]);
    assert!(
        row_of(&agents, "#escalations").is_some(),
        "{}",
        lines.join("\n")
    );
}

#[test]
fn clicking_a_ticket_row_opens_its_channel_with_the_composer() {
    let ws = showcase();
    let (mut app, _, _, hits) = live_app(ws.repo_root());
    let cid = hits
        .agents_rows
        .iter()
        .map(|(_, c)| c.clone())
        .find(|c| c.ends_with("t-104-sqlite-wal-checkpoint"))
        .expect("t-104 ticket row");
    let y = agents_row_y(&hits, &cid);
    let action = click(&mut app, &hits, 10, y);
    assert_eq!(action, AppAction::SelectionChanged);
    assert_eq!(app.selected_feed, FeedLoadTarget::Channel(cid));
    assert_eq!(app.dashboard_focus, DashboardFocus::Channel);
    assert!(app.is_feed_channel_composer_active());
}

#[test]
fn clicking_a_channel_row_opens_that_channel() {
    let ws = showcase();
    let (mut app, _, _, hits) = live_app(ws.repo_root());
    let y = agents_row_y(&hits, "intake");
    assert_eq!(click(&mut app, &hits, 10, y), AppAction::SelectionChanged);
    assert_eq!(app.selected_feed, FeedLoadTarget::Channel("intake".into()));
    assert!(app.is_feed_channel_composer_active());
}

#[test]
fn branch_toggle_collapses_without_changing_selection_or_focus() {
    let ws = showcase();
    let (mut app, _, mut terminal, hits) = live_app(ws.repo_root());
    let (rect, slug) = hits.branch_toggles.first().cloned().expect("◈ toggle");
    let before_feed = app.selected_feed.clone();
    let before_focus = app.dashboard_focus;
    let before_rows = hits.agents_rows.len();

    assert_eq!(click(&mut app, &hits, rect.x, rect.y), AppAction::None);
    assert!(app.collapsed_branches.contains(&slug));
    assert_eq!(app.selected_feed, before_feed);
    assert_eq!(app.dashboard_focus, before_focus);
    let hits = draw(&mut terminal, &mut app);
    assert!(hits.agents_rows.len() < before_rows, "children hide");

    // A second click expands it again.
    let (rect, _) = hits.branch_toggles.first().cloned().unwrap();
    click(&mut app, &hits, rect.x, rect.y);
    assert!(!app.collapsed_branches.contains(&slug));
}

#[test]
fn tab_cycles_agents_list_channel_with_matching_footers() {
    let ws = showcase();
    let footer = |script: &str| {
        let (app, lines) = headless(ws.repo_root(), script);
        (
            app.dashboard_focus,
            lines.last().unwrap().trim_end().to_string(),
        )
    };
    assert_eq!(
        footer(""),
        (DashboardFocus::Agents, AGENTS_FOOTER.to_string())
    );
    assert_eq!(
        footer("Tab"),
        (DashboardFocus::List, LIST_FOOTER.to_string())
    );
    assert_eq!(
        footer("Tab,Tab"),
        (DashboardFocus::Channel, COMPOSER_FOOTER.to_string())
    );
    assert_eq!(
        footer("Tab,Tab,Tab"),
        (DashboardFocus::Agents, AGENTS_FOOTER.to_string())
    );
    // BackTab reverses; the composer's BackTab returns to the list.
    assert_eq!(footer("BackTab").0, DashboardFocus::Channel);
    assert_eq!(footer("Tab,Tab,BackTab").0, DashboardFocus::List);
    // Esc focuses the tab bar.
    let (app, lines) = headless(ws.repo_root(), "Esc");
    assert!(app.tabs_focused);
    assert_eq!(lines.last().unwrap().trim_end(), TABS_FOOTER);
}

#[test]
fn typing_in_general_sends_through_the_channel_path() {
    let ws = showcase();
    let (mut app, _, _, _) = live_app(ws.repo_root());
    let mut last = AppAction::None;
    for k in parse_key_sequence("i,h,i,Enter").unwrap() {
        last = app.handle_key(k);
    }
    match last {
        AppAction::SendChannelMessage { channel_id, draft } => {
            assert_eq!(channel_id, "general");
            assert_eq!(draft.text, "hi");
        }
        other => panic!("expected a #general send, got {other:?}"),
    }
}
