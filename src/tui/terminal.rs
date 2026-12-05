//! RAII terminal setup/teardown and thread-scoped panic restoration for the native TUI.

use std::io::{self, Stdout, Write};
use std::sync::{Mutex, Once};
use std::thread::{self, ThreadId};
#[cfg(unix)]
use std::time::Instant;

use anyhow::{Context, Result};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::{Hide, Show};
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

use crate::supervisor::SupervisorLogSink;

struct ActiveTuiState {
    thread_id: ThreadId,
    log_sink: Option<SupervisorLogSink>,
}

/// One-shot color probe: OSC 11 (background) then OSC 4;6 (ANSI Cyan), BEL-terminated.
pub(crate) const COLOR_QUERIES: &[u8] = b"\x1b]11;?\x07\x1b]4;6;?\x07";

/// Writes the color probe as a single buffer and flushes it.
pub(crate) fn write_color_queries<W: Write>(w: &mut W) -> io::Result<()> {
    w.write_all(COLOR_QUERIES)?;
    w.flush()
}

static ACTIVE_TUI: Mutex<Option<ActiveTuiState>> = Mutex::new(None);
static PANIC_HOOK_ONCE: Once = Once::new();

fn restore_terminal_best_effort() {
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        Show
    );
}

fn install_panic_hook_once() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_info| {
            let current = thread::current().id();
            enum Action {
                RestoreAndChain,
                LogToSink(Option<SupervisorLogSink>),
                ChainOnly,
            }

            let action = {
                let mut guard = ACTIVE_TUI.lock().unwrap_or_else(|e| e.into_inner());
                match guard.as_ref() {
                    Some(state) if state.thread_id == current => {
                        // TUI thread panicked: take ownership of restoration once and chain.
                        *guard = None;
                        Action::RestoreAndChain
                    }
                    Some(state) => {
                        // A non-TUI background thread (supervisor, worker, etc.) panicked
                        // while the TUI owns the terminal. Never tear down raw mode / alt
                        // screen or print raw panic text over the TUI.
                        Action::LogToSink(state.log_sink.clone())
                    }
                    None => Action::ChainOnly,
                }
            };

            match action {
                Action::RestoreAndChain => {
                    restore_terminal_best_effort();
                    prev_hook(panic_info);
                }
                Action::LogToSink(Some(sink)) => {
                    let thread_name = thread::current().name().unwrap_or("unnamed").to_string();
                    sink.log(format!(
                        "[ab up] background thread `{thread_name}` panicked: {panic_info}"
                    ));
                }
                Action::LogToSink(None) => {
                    // Suppress stderr writes while an active standalone TUI owns the screen.
                }
                Action::ChainOnly => {
                    prev_hook(panic_info);
                }
            }
        }));
    });
}

/// RAII guard owning raw mode and the alternate screen for the active TUI thread.
///
/// Restores terminal state cleanly on normal exit or TUI-thread panic, while preventing
/// panics in background supervisor/worker threads from tearing down or corrupting the
/// alternate screen mid-draw.
pub struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    pub fn enter(log_sink: Option<SupervisorLogSink>) -> Result<Self> {
        install_panic_hook_once();

        enable_raw_mode().context("failed to enable terminal raw mode")?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            Hide
        ) {
            let _ = disable_raw_mode();
            return Err(err).context("failed to enter alternate terminal screen");
        }

        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                restore_terminal_best_effort();
                return Err(err).context("failed to initialize ratatui terminal backend");
            }
        };

        {
            let mut guard = ACTIVE_TUI.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(ActiveTuiState {
                thread_id: thread::current().id(),
                log_sink,
            });
        }

        Ok(Self { terminal })
    }

    /// Writes the OSC 11 / OSC 4;6 color queries and returns the instant the write returned
    /// (`sent_at`).
    ///
    /// This is an ordinary blocking terminal write, exactly like `enter()` and `draw()`; no
    /// reply is awaited here. Write errors are ignored: the caller arms the reply filter
    /// regardless, which only costs the Esc delay. A partially written OSC is aborted by
    /// the next `ESC` that `draw()` writes.
    #[cfg(unix)]
    pub fn send_color_queries(&mut self) -> Instant {
        let _ = write_color_queries(self.terminal.backend_mut());
        Instant::now()
    }

    pub fn terminal_mut(&mut self) -> &mut Terminal<CrosstermBackend<Stdout>> {
        &mut self.terminal
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let should_restore = {
            let mut guard = ACTIVE_TUI.lock().unwrap_or_else(|e| e.into_inner());
            guard.take().is_some()
        };
        if should_restore {
            restore_terminal_best_effort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_color_queries_writes_exact_single_buffer() {
        let mut out = Vec::new();
        write_color_queries(&mut out).unwrap();
        assert_eq!(out, b"\x1b]11;?\x07\x1b]4;6;?\x07");
    }

    struct FailingWriter;
    impl Write for FailingWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("boom"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_color_queries_reports_writer_errors() {
        // The caller (`send_color_queries`) ignores this and still arms the filter.
        assert!(write_color_queries(&mut FailingWriter).is_err());
    }
}
