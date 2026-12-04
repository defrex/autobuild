//! Native Rust Terminal UI (`ratatui` + `crossterm`) for Autobuild 2.0.
//!
//! Queries `.autobuild/board.db` directly via [`Board`] and tails live turn
//! transcripts from `.autobuild/artifacts/runs/` with zero HTTP overhead.

pub mod app;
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

pub use app::{App, AppAction, DetailTarget, FocusPane, parse_frame_size, parse_key_sequence};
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

    let initial = loader.load_full(None, None)?;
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

        guard.terminal_mut().draw(|frame| ui::render(frame, &app))?;

        let mut force_refresh = false;
        if event::poll(EVENT_POLL_TIMEOUT)?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            match app.handle_key(key) {
                AppAction::Quit => break,
                AppAction::SelectionChanged => force_refresh = true,
                AppAction::None => {}
            }
        }

        if app.should_quit {
            break;
        }

        if force_refresh || last_poll.elapsed() >= opts.poll_interval {
            last_poll = Instant::now();
            let sel_build = app.selected_build_slug().map(str::to_string);
            let sel_channel = app.selected_channel_for_load().map(str::to_string);
            match loader.poll_updates(sel_build.as_deref(), sel_channel.as_deref()) {
                Ok(TuiPollUpdate::Full(snap)) => {
                    app.apply_snapshot(*snap);
                    app.last_error = None;
                }
                Ok(TuiPollUpdate::LiveEventsOnly {
                    tailed_turn,
                    live_events,
                }) => {
                    app.apply_live_events(tailed_turn.map(|b| *b), live_events);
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

    let initial = loader.load_full(None, None)?;
    app.apply_snapshot(initial);

    for &key in keys {
        match app.handle_key(key) {
            AppAction::Quit => break,
            AppAction::SelectionChanged => {
                let sel_build = app.selected_build_slug().map(str::to_string);
                let sel_channel = app.selected_channel_for_load().map(str::to_string);
                let snap = loader.load_full(sel_build.as_deref(), sel_channel.as_deref())?;
                app.apply_snapshot(snap);
            }
            AppAction::None => {}
        }
    }

    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|frame| ui::render(frame, &app))?;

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
        assert!(frame_120.contains("Builds (5)"));
        assert!(frame_120.contains("t-102-streaming-log-tailer"));
        assert!(frame_120.contains("#escalations"));
        assert!(frame_120.contains("#merges"));
        assert!(frame_120.contains("[*] Builds"));

        // Scripted keys: `j` moves to next build, `Tab` moves focus to Channels.
        let keys = parse_key_sequence("j,Tab").unwrap();
        let frame_80 =
            render_frame_to_string(fixture.repo_root(), 80, 24, &keys, Some("showcase")).unwrap();
        assert!(frame_80.contains("[*] Channels"));
        assert_ne!(frame_120, frame_80);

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
        assert!(frame.contains("Builds (0)"));
        assert!(frame.contains("(no builds)"));
        assert!(frame.contains("(no messages)"));
        assert!(frame.contains("#general"));
        assert!(frame.contains("#escalations"));
    }
}
