//! Native Rust Terminal UI (`ratatui` + `crossterm`) for Autobuild 2.0.
//!
//! Queries `.autobuild/board.db` directly via [`Board`] and tails live turn
//! transcripts from `.autobuild/artifacts/runs/` with zero HTTP overhead.

pub mod app;
pub mod composer;
pub mod data;
pub mod terminal;
pub mod ui;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{self, Event, KeyEvent, KeyEventKind};

use crate::supervisor::{SupervisorLogBuffer, SupervisorLogSink};

pub use app::{
    App, AppAction, BuildStatusInfo, BuildTreeRow, FeedItem, FeedModalFocus, FocusPane,
    GanttWindow, HitRegions, StatusTone, ZoomPane, parse_frame_size, parse_key_sequence,
};
use data::{TuiDataLoader, TuiPollUpdate};
use terminal::TerminalGuard;

pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(200);
const EVENT_POLL_TIMEOUT: Duration = Duration::from_millis(100);

pub struct TuiOptions {
    pub repo_root: PathBuf,
    pub web_url: Option<String>,
    pub fixture_label: Option<String>,
    pub supervisor_logs: Option<Arc<SupervisorLogBuffer>>,
    pub log_sink: Option<SupervisorLogSink>,
    pub external_shutdown: Option<Arc<AtomicBool>>,
    pub supervisor_finished: Option<Arc<AtomicBool>>,
    pub poll_interval: Duration,
}

impl TuiOptions {
    pub fn standalone(repo_root: PathBuf, fixture_label: Option<String>) -> Self {
        Self {
            repo_root,
            web_url: None,
            fixture_label,
            supervisor_logs: None,
            log_sink: None,
            external_shutdown: None,
            supervisor_finished: None,
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }
}

/// Runs the interactive live TUI until the user quits (`q` / `Ctrl-C`) or
/// `external_shutdown` becomes true.
pub fn run_live(opts: TuiOptions) -> Result<()> {
    let mut loader = TuiDataLoader::new(opts.repo_root.clone());
    let mut app = App::new(opts.web_url, opts.fixture_label);

    let initial = loader.load_full(app.active_feed_load_target())?;
    app.apply_snapshot(initial);
    if let Some(buf) = &opts.supervisor_logs {
        app.supervisor_logs = buf.snapshot();
    }

    let mut guard = TerminalGuard::enter(opts.log_sink)?;
    let mut last_poll = Instant::now();

    loop {
        if let Some(shutdown) = &opts.external_shutdown
            && shutdown.load(Ordering::SeqCst)
        {
            break;
        }
        if let Some(finished) = &opts.supervisor_finished
            && finished.load(Ordering::SeqCst)
        {
            app.supervisor_stopped = true;
        }
        if let Some(buf) = &opts.supervisor_logs {
            app.supervisor_logs = buf.snapshot();
        }

        let mut last_hits = HitRegions::default();
        guard.terminal_mut().draw(|frame| {
            last_hits = ui::render(frame, &app);
        })?;
        app.sync_layout_metrics(&last_hits);

        let mut force_refresh = false;
        let mut quit_now = false;
        if event::poll(EVENT_POLL_TIMEOUT)? {
            // Drain queued input bursts (e.g. rapid mouse movement / trackpad scroll) before
            // redrawing so hover and scrolling stay crisp with zero backlog lag.
            loop {
                let action = match event::read()? {
                    Event::Key(key)
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                    {
                        app.handle_key(key)
                    }
                    Event::Mouse(mouse) => app.handle_mouse(mouse, &last_hits),
                    Event::Paste(text) => {
                        app.handle_paste(&text);
                        AppAction::None
                    }
                    _ => AppAction::None,
                };
                match action {
                    AppAction::Quit => {
                        quit_now = true;
                        break;
                    }
                    AppAction::SelectionChanged => force_refresh = true,
                    AppAction::SendDirectorMessage(body) => {
                        if let Err(err) = loader.post_director_message(&body) {
                            app.last_error = Some(format!("failed to send: {err:#}"));
                            app.status_notice = None;
                        } else {
                            app.last_error = None;
                            force_refresh = true;
                        }
                    }
                    AppAction::None => {}
                }
                if !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }

        if quit_now || app.should_quit {
            break;
        }

        if force_refresh || last_poll.elapsed() >= opts.poll_interval {
            last_poll = Instant::now();
            let target = app.active_feed_load_target().cloned();
            match loader.poll_updates(target.as_ref()) {
                Ok(TuiPollUpdate::Full(snap)) => {
                    app.apply_snapshot(*snap);
                    app.last_error = None;
                }
                Ok(TuiPollUpdate::AgentStreamOnly {
                    agent_turn,
                    events,
                    raw_lines,
                }) => {
                    app.apply_agent_stream(agent_turn.map(|b| *b), events, raw_lines);
                    app.last_error = None;
                }
                Ok(TuiPollUpdate::Unchanged) => {
                    app.last_error = None;
                }
                Err(err) => {
                    app.last_error = Some(format!("{err:#}"));
                }
            }
        }
    }

    Ok(())
}

/// Renders the TUI headlessly into [`TestBackend`] at `(width, height)`, optionally
/// replaying scripted key presses, and returns trimmed plain-text lines without touching
/// the real terminal or mutating Board read cursors/wakes.
pub fn render_frame_to_string(
    repo_root: &Path,
    width: u16,
    height: u16,
    keys: &[KeyEvent],
    fixture_label: Option<&str>,
) -> Result<String> {
    let mut loader = TuiDataLoader::new(repo_root.to_path_buf());
    let mut app = App::new(None, fixture_label.map(str::to_string));

    let initial = loader.load_full(app.active_feed_load_target())?;
    app.apply_snapshot(initial);

    for &key in keys {
        match app.handle_key(key) {
            AppAction::Quit => break,
            AppAction::SelectionChanged => {
                let target = app.active_feed_load_target().cloned();
                let snap = loader.load_full(target.as_ref())?;
                app.apply_snapshot(snap);
            }
            AppAction::SendDirectorMessage(_) | AppAction::None => {
                // Headless frame dumps remain strictly read-only.
            }
        }
    }

    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|frame| {
        let _ = ui::render(frame, &app);
    })?;

    let buffer = terminal.backend().buffer();
    let mut lines = Vec::with_capacity(height as usize);
    for y in 0..height {
        let mut row = String::with_capacity(width as usize);
        for x in 0..width {
            if let Some(cell) = buffer.cell((x, y)) {
                row.push_str(cell.symbol());
            }
        }
        lines.push(row.trim_end().to_string());
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::Board;
    use crate::config::board_db_path;
    use crate::fixtures::{FixtureScenario, FixtureWorkspace};

    #[test]
    fn test_backend_renders_showcase_and_responds_to_keys_without_mutating_cursors() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();

        let board_before = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        let unreads_before = board_before.list_channel_unreads("user").unwrap();
        let wakes_before = board_before.list_pending_wakes(None).unwrap().len();
        drop(board_before);

        let frame_120 =
            render_frame_to_string(fixture.repo_root(), 120, 40, &[], Some("showcase")).unwrap();
        assert!(frame_120.contains("Autobuild 2.0"));
        assert!(frame_120.contains("[FIXTURE: showcase]"));
        assert!(frame_120.contains("Builds (12/13"));
        assert!(frame_120.contains("t-105-observability-v2"));
        assert!(frame_120.contains("COLLECTING"));
        assert!(frame_120.contains("QUEUED"));
        assert!(frame_120.contains("t-102-streaming-log-tailer"));
        assert!(frame_120.contains("Briefing"));
        assert!(frame_120.contains("NEEDS YOUR INPUT"));
        assert!(frame_120.contains("@director"));

        // Scripted keys: `j,Tab` changes build selection and focuses Briefing; `f` opens Feeds modal.
        let keys = parse_key_sequence("j,Tab").unwrap();
        let frame_80 =
            render_frame_to_string(fixture.repo_root(), 80, 24, &keys, Some("showcase")).unwrap();
        assert!(frame_80.contains("[*] Briefing"));
        assert_ne!(frame_120, frame_80);

        let modal_keys = parse_key_sequence("f").unwrap();
        let frame_modal =
            render_frame_to_string(fixture.repo_root(), 120, 40, &modal_keys, Some("showcase"))
                .unwrap();
        assert!(frame_modal.contains("Feeds"));
        assert!(frame_modal.contains("#escalations"));
        assert!(frame_modal.contains("#merges"));

        // Rendering & navigating must be strictly read-only (no cursor/wake mutations).
        let board_after = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        let unreads_after = board_after.list_channel_unreads("user").unwrap();
        let wakes_after = board_after.list_pending_wakes(None).unwrap().len();
        assert_eq!(unreads_before, unreads_after);
        assert_eq!(wakes_before, wakes_after);
    }

    #[test]
    fn test_backend_renders_empty_fixture_cleanly() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Empty, false).unwrap();
        let frame =
            render_frame_to_string(fixture.repo_root(), 100, 30, &[], Some("empty")).unwrap();
        assert!(frame.contains("Autobuild 2.0"));
        assert!(frame.contains("[FIXTURE: empty]"));
        assert!(frame.contains("Builds (0"));
        assert!(frame.contains("(no active builds"));
        assert!(frame.contains("Briefing"));
        assert!(frame.contains("Nothing needs your input"));
        assert!(frame.contains("(no messages)"));
    }

    #[test]
    fn sticky_agent_stays_pinned_after_finishing_until_defocused() {
        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let mut loader = TuiDataLoader::new(fixture.repo_root().to_path_buf());
        let mut app = App::new(None, Some("showcase".to_string()));
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);

        // Select the first running agent inside the Feeds modal (`@coder:t-102-streaming-log-tailer`).
        let initial_running = app.active_turn_runs.len();
        assert_eq!(initial_running, 8);
        let active_id = app.active_turn_runs[0].id.clone();
        app.feeds_open = true;
        app.selected_feed = data::FeedLoadTarget::Agent(active_id.clone());
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        assert_eq!(app.visible_agents().len(), initial_running);
        assert!(
            app.visible_agents()
                .iter()
                .any(|(t, running)| t.id == active_id && *running)
        );

        // Finish that turn on the Board.
        let mut board = Board::open(&board_db_path(fixture.repo_root())).unwrap();
        board
            .finish_turn_run(&active_id, Some(0), 12000, None, None)
            .unwrap();
        drop(board);

        // Reload: agent is no longer active, yet stays pinned because it is focused.
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        assert_eq!(app.active_turn_runs.len(), initial_running - 1);
        assert_eq!(app.visible_agents().len(), initial_running);
        assert!(
            app.visible_agents()
                .iter()
                .any(|(t, running)| t.id == active_id && !*running)
        );

        // Switching to `#general` clears the sticky finished agent immediately.
        app.select_channel("general".to_string());
        assert_eq!(app.visible_agents().len(), initial_running - 1);
        assert!(!app.visible_agents().iter().any(|(t, _)| t.id == active_id));
    }

    #[test]
    fn mouse_hover_click_focus_double_click_and_scroll_work() {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let mut loader = TuiDataLoader::new(fixture.repo_root().to_path_buf());
        let mut app = App::new(None, Some("showcase".to_string()));
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);

        let backend = TestBackend::new(130, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut hits = HitRegions::default();
        terminal
            .draw(|frame| {
                hits = ui::render(frame, &app);
            })
            .unwrap();

        assert!(hits.build_rows.len() >= 3);
        let (row2_y, row2_slug) = hits.build_rows[1].clone();
        let builds_x = hits.builds_pane.unwrap().x + 4;

        // Hover over row 2 sets hovered_build_slug.
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: builds_x,
                row: row2_y,
                modifiers: KeyModifiers::NONE,
            },
            &hits,
        );
        assert_eq!(app.hovered_build_slug.as_deref(), Some(row2_slug.as_str()));

        // Click @director input box focuses DirectorInput.
        let input_rect = hits.director_input_pane.unwrap();
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: input_rect.x + 2,
                row: input_rect.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &hits,
        );
        assert_eq!(app.focus, FocusPane::DirectorInput);

        // Click Briefing box focuses Briefing.
        let briefing_rect = hits.briefing_pane.unwrap();
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: briefing_rect.x + 2,
                row: briefing_rect.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &hits,
        );
        assert_eq!(app.focus, FocusPane::Briefing);

        // Single-click row 2 focuses Builds and selects row 2.
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: builds_x,
                row: row2_y,
                modifiers: KeyModifiers::NONE,
            },
            &hits,
        );
        assert_eq!(app.focus, FocusPane::Builds);
        assert_eq!(app.selected_build_slug.as_deref(), Some(row2_slug.as_str()));
        assert!(!app.feeds_open);

        // Immediate second click (double-click) opens the Feeds modal to that build's channel.
        let act = app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: builds_x,
                row: row2_y,
                modifiers: KeyModifiers::NONE,
            },
            &hits,
        );
        assert_eq!(act, AppAction::SelectionChanged);
        assert!(app.feeds_open);

        // Re-render full-screen Feed mode and verify clicking `[← Builds]` returns to Build mode.
        terminal
            .draw(|frame| {
                hits = ui::render(frame, &app);
            })
            .unwrap();
        let back_rect = hits
            .back_to_builds
            .expect("back_to_builds pill expected in Feed mode");
        let act = app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: back_rect.x + 1,
                row: back_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &hits,
        );
        assert_eq!(act, AppAction::SelectionChanged);
        assert!(!app.feeds_open);
    }
}
