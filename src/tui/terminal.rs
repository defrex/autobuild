//! RAII terminal setup/teardown and thread-scoped panic restoration for the native TUI.

use std::io::{self, Stdout};
use std::sync::{Mutex, Once};
use std::thread::{self, ThreadId};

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
