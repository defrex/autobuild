//! RAII terminal setup/teardown and thread-scoped panic restoration for the native TUI.

use std::io::{self, Stdout, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once};
use std::thread::{self, ThreadId};
#[cfg(unix)]
use std::time::Instant;

use anyhow::{Context, Result};
use ratatui::Terminal;
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::crossterm::cursor::{Hide, Show};
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    PopKeyboardEnhancementFlags,
};
#[cfg(unix)]
use ratatui::crossterm::event::{KeyboardEnhancementFlags, PushKeyboardEnhancementFlags};
use ratatui::crossterm::execute;
use ratatui::crossterm::style::Colored;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Position, Size};
use ratatui::style::Color;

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

/// A [`Backend`] wrapper that, when `strip_colors` is set, resets every drawn cell's
/// foreground, background and underline colors before the inner backend diffs them.
///
/// Under `NO_COLOR`, crossterm still emits its color commands but with empty parameters, so
/// ratatui's `SetColors` becomes `ESC[;m`: an SGR *reset* that silently drops the active
/// REVERSED/BOLD/... modifiers mid-run (ratatui only re-sends modifiers when they change).
/// With every color at `Reset` the inner backend never emits a color command inside a frame,
/// so modifiers survive across differently colored spans. Color output was already disabled
/// in that mode, so nothing visible is lost.
pub struct ColorSafeBackend<B> {
    inner: B,
    strip_colors: bool,
}

impl<B> ColorSafeBackend<B> {
    pub fn new(inner: B, strip_colors: bool) -> Self {
        Self {
            inner,
            strip_colors,
        }
    }

    /// Wraps `inner`, stripping colors exactly when crossterm has color output disabled
    /// (`NO_COLOR` set and non-empty, or `force_color_output(false)`).
    pub fn for_crossterm(inner: B) -> Self {
        Self::new(inner, Colored::ansi_color_disabled_memoized())
    }

    pub fn inner(&self) -> &B {
        &self.inner
    }
}

/// `cell` with its colors reset (modifiers, symbol and skip flag untouched).
fn colorless(cell: &Cell) -> Cell {
    let mut c = cell.clone();
    c.fg = Color::Reset;
    c.bg = Color::Reset;
    c.underline_color = Color::Reset;
    c
}

impl<B: Backend> Backend for ColorSafeBackend<B> {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        if !self.strip_colors {
            return self.inner.draw(content);
        }
        let cells: Vec<(u16, u16, Cell)> = content.map(|(x, y, c)| (x, y, colorless(c))).collect();
        self.inner.draw(cells.iter().map(|(x, y, c)| (*x, *y, c)))
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.inner.append_lines(n)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.inner.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.inner)
    }
}

impl<B: Write> Write for ColorSafeBackend<B> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Write::flush(&mut self.inner)
    }
}

/// The live TUI's terminal type.
pub type LiveTerminal = Terminal<ColorSafeBackend<CrosstermBackend<Stdout>>>;

static ACTIVE_TUI: Mutex<Option<ActiveTuiState>> = Mutex::new(None);
static PANIC_HOOK_ONCE: Once = Once::new();

/// Whether a Kitty keyboard-protocol push (`CSI >1u`) may have reached the terminal and is
/// still owed a pop. Swapped to `false` by the single restore that pops it.
static KEYBOARD_ENHANCEMENT_PUSHED: AtomicBool = AtomicBool::new(false);

/// Pushes Kitty keyboard-protocol flag 1 (disambiguate escape codes) so terminals that
/// implement it report Shift+Enter as `CSI 13;2u`. No capability query is sent, so startup
/// never waits on a reply; terminals without the protocol ignore the private-marker CSI.
///
/// `pushed` is set *before* the write: part or all of `CSI >1u` may reach the terminal even
/// when the write or flush reports an error, so the attempt itself is what owes a pop.
#[cfg(unix)]
fn push_keyboard_enhancement<W: Write>(w: &mut W, pushed: &AtomicBool) {
    pushed.store(true, Ordering::SeqCst);
    let _ = execute!(
        w,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
}

/// crossterm's Windows command path returns `Unsupported` without writing anything, so
/// there is nothing to push and nothing to pop.
#[cfg(not(unix))]
fn push_keyboard_enhancement<W: Write>(_w: &mut W, _pushed: &AtomicBool) {}

/// Writes the terminal-mode teardown. The keyboard pop (if owed) goes first, while still on
/// the alternate screen whose flag stack it was pushed on, and in its own `execute!` so a
/// failed pop write or flush never skips leaving the alternate screen.
fn write_restore_sequence<W: Write>(w: &mut W, pop_keyboard: bool) {
    if pop_keyboard {
        let _ = execute!(w, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        w,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        Show
    );
}

fn restore_terminal_best_effort() {
    let _ = disable_raw_mode();
    write_restore_sequence(
        &mut io::stdout(),
        KEYBOARD_ENHANCEMENT_PUSHED.swap(false, Ordering::SeqCst),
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

/// RAII guard owning the active TUI thread's terminal modes: raw mode, the alternate
/// screen, mouse capture, bracketed paste, hidden cursor, and Kitty keyboard-protocol
/// disambiguation (flag 1, pushed on the alternate screen).
///
/// Restores terminal state cleanly on normal exit or TUI-thread panic, while preventing
/// panics in background supervisor/worker threads from tearing down or corrupting the
/// alternate screen mid-draw.
pub struct TerminalGuard {
    terminal: LiveTerminal,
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
        // After the alternate screen is entered: main and alternate screens keep independent
        // keyboard-flag stacks, so the user's shell screen is never touched. Never fails startup.
        push_keyboard_enhancement(&mut stdout, &KEYBOARD_ENHANCEMENT_PUSHED);

        let backend = ColorSafeBackend::for_crossterm(CrosstermBackend::new(stdout));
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

    pub fn terminal_mut(&mut self) -> &mut LiveTerminal {
        &mut self.terminal
    }

    /// Writes `ESC ] 52 ; c ; <base64> BEL` for `text` and flushes. Returns false (writing
    /// nothing) when `text` is over the OSC 52 cap.
    pub fn write_osc52(&mut self, text: &str) -> io::Result<bool> {
        write_osc52_to(self.terminal.backend_mut(), text)
    }
}

/// Writes the OSC 52 clipboard sequence for `text` to `w` as one buffer and flushes it.
pub(crate) fn write_osc52_to<W: Write>(w: &mut W, text: &str) -> io::Result<bool> {
    let Some(seq) = super::clipboard_copy::osc52_sequence(text) else {
        return Ok(false);
    };
    w.write_all(&seq)?;
    w.flush()?;
    Ok(true)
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

    const PUSH: &[u8] = b"\x1b[>1u";
    const POP: &[u8] = b"\x1b[<1u";
    const LEAVE_ALT: &[u8] = b"\x1b[?1049l";

    fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
        hay.windows(needle.len()).position(|w| w == needle)
    }

    fn count(hay: &[u8], needle: &[u8]) -> usize {
        hay.windows(needle.len()).filter(|w| *w == needle).count()
    }

    /// Accepts every byte, then fails every flush.
    #[derive(Default)]
    struct FlushFailWriter(Vec<u8>);
    impl Write for FlushFailWriter {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("flush failed"))
        }
    }

    /// Fails any write containing the keyboard pop; accepts everything else.
    #[derive(Default)]
    struct PopFailWriter(Vec<u8>);
    impl Write for PopFailWriter {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            if find(b, POP).is_some() {
                return Err(io::Error::other("pop failed"));
            }
            self.0.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[cfg(unix)]
    #[test]
    fn push_keyboard_enhancement_writes_flag_one_and_records_it() {
        let pushed = AtomicBool::new(false);
        let mut out = Vec::new();
        push_keyboard_enhancement(&mut out, &pushed);
        assert_eq!(out, PUSH);
        assert!(pushed.load(Ordering::SeqCst));
    }

    #[cfg(unix)]
    #[test]
    fn push_with_failed_flush_still_owes_exactly_one_pop_before_leaving_alt_screen() {
        let pushed = AtomicBool::new(false);
        let mut w = FlushFailWriter::default();
        push_keyboard_enhancement(&mut w, &pushed);
        assert_eq!(w.0, PUSH, "the full push reached the writer");
        assert!(
            pushed.load(Ordering::SeqCst),
            "ambiguous push must be recorded"
        );

        let mut r = FlushFailWriter::default();
        write_restore_sequence(&mut r, pushed.swap(false, Ordering::SeqCst));
        let pop = find(&r.0, POP).expect("pop attempted");
        let leave = find(&r.0, LEAVE_ALT).expect("leave alt screen still written");
        assert!(pop < leave, "pop must precede leaving the alternate screen");
        assert_eq!(count(&r.0, POP), 1);

        // A second restore (e.g. Drop after the panic hook) owes no pop.
        let mut again = Vec::new();
        write_restore_sequence(&mut again, pushed.swap(false, Ordering::SeqCst));
        assert_eq!(count(&again, POP), 0);
    }

    #[cfg(unix)]
    #[test]
    fn push_with_writer_failing_from_the_start_is_still_recorded() {
        let pushed = AtomicBool::new(false);
        push_keyboard_enhancement(&mut FailingWriter, &pushed);
        assert!(pushed.load(Ordering::SeqCst));
    }

    #[test]
    fn failed_pop_does_not_skip_leaving_the_alt_screen() {
        let mut w = PopFailWriter::default();
        write_restore_sequence(&mut w, true);
        assert_eq!(count(&w.0, POP), 0, "the pop write was rejected");
        assert!(
            find(&w.0, LEAVE_ALT).is_some(),
            "{:?}",
            String::from_utf8_lossy(&w.0)
        );
        assert!(find(&w.0, b"\x1b[?25h").is_some(), "cursor shown");
    }

    #[test]
    fn restore_without_push_never_pops() {
        let mut out = Vec::new();
        write_restore_sequence(&mut out, false);
        assert!(find(&out, b"\x1b[<").is_none());
        assert!(find(&out, LEAVE_ALT).is_some());
    }
}
