//! Foreground `ab up` orchestration (ADR 021 §4): the supervisor on its own thread, the TUI on
//! the calling thread, and the decision whether a decided restart still re-execs.
//!
//! The supervisor's shutdown signal is bridged both ways into the TUI's `external_shutdown`
//! flag, so a restart decision ends the TUI (restoring the terminal) *before* the drain
//! finishes. That TUI exit is never a user quit. A user quit is only a quit key in the TUI
//! ([`TuiExit::Quit`]) or a termination signal (`user_signal`, set by the process's signal
//! handler alongside `shutdown`); either one wins over a restart.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use anyhow::{Context, Result};

use crate::supervisor::ExitAction;
use crate::tui::TuiExit;

/// Sets the flag when dropped (the supervisor thread ended, however it ended).
struct FinishFlag(Arc<AtomicBool>);

impl Drop for FinishFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Flags shared between the signal handler, the supervisor thread and the TUI.
#[derive(Clone, Default)]
pub struct ForegroundFlags {
    /// Bridged into the supervisor's shutdown signal; the TUI's `external_shutdown`.
    pub shutdown: Arc<AtomicBool>,
    /// Set by SIGINT/SIGTERM/SIGHUP (together with `shutdown`): a user quit.
    pub user_signal: Arc<AtomicBool>,
    /// Set once the supervisor thread ended; the TUI's `supervisor_finished`.
    pub supervisor_finished: Arc<AtomicBool>,
}

/// The action `ab up` takes after both the TUI and the supervisor ended: a user quit
/// suppresses a restart; everything else (including a failed restart) stands.
pub fn foreground_exit_action(action: ExitAction, tui: TuiExit, user_signal: bool) -> ExitAction {
    let user_quit = tui == TuiExit::Quit || user_signal;
    if user_quit && action == ExitAction::Restart {
        ExitAction::Quit
    } else {
        action
    }
}

/// Runs `supervisor` (given `flags.shutdown`) on an `ab-supervisor` thread and `tui` on this
/// one, then `after_tui` (the terminal is restored by then), then requests shutdown, joins the
/// supervisor and returns [`foreground_exit_action`].
pub fn run_foreground(
    flags: &ForegroundFlags,
    supervisor: impl FnOnce(Arc<AtomicBool>) -> Result<ExitAction> + Send + 'static,
    tui: impl FnOnce() -> Result<TuiExit>,
    after_tui: impl FnOnce(),
) -> Result<ExitAction> {
    let finished = FinishFlag(Arc::clone(&flags.supervisor_finished));
    let sup_shutdown = Arc::clone(&flags.shutdown);
    let sup_handle = thread::Builder::new()
        .name("ab-supervisor".to_string())
        .spawn(move || -> Result<ExitAction> {
            let _finished = finished;
            let action = supervisor(Arc::clone(&sup_shutdown))?;
            if action != ExitAction::Quit {
                // End the TUI (if the bridge has not already) so the terminal is restored
                // before the re-exec.
                sup_shutdown.store(true, Ordering::SeqCst);
            }
            Ok(action)
        })
        .context("failed to spawn ab-supervisor thread")?;

    let tui_res = tui();
    after_tui();
    flags.shutdown.store(true, Ordering::SeqCst);

    let sup_res = match sup_handle.join() {
        Ok(res) => res,
        Err(_) => Err(anyhow::anyhow!("supervisor thread panicked")),
    };
    let tui_exit = tui_res?;
    let action = sup_res?;
    // Read after the join: a signal during the drain also wins.
    Ok(foreground_exit_action(
        action,
        tui_exit,
        flags.user_signal.load(Ordering::SeqCst),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_user_quit_suppresses_a_restart() {
        use ExitAction::*;
        let aborted = RestartAborted("x".into());
        assert_eq!(
            foreground_exit_action(Restart, TuiExit::Shutdown, false),
            Restart
        );
        assert_eq!(foreground_exit_action(Restart, TuiExit::Quit, false), Quit);
        assert_eq!(
            foreground_exit_action(Restart, TuiExit::Shutdown, true),
            Quit
        );
        assert_eq!(
            foreground_exit_action(aborted.clone(), TuiExit::Quit, true),
            aborted
        );
        assert_eq!(foreground_exit_action(Quit, TuiExit::Shutdown, false), Quit);
    }
}
