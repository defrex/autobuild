//! Headless recording of a fixture session to an [asciicast v2] file (`ab ui --fixture
//! --record <SCRIPT>`).
//!
//! A recording runs the TUI against a fixture workspace on a virtual clock: frame `i` is
//! rendered at video time `t = i / fps`, the TUI's wall clock reads
//! `fixture now + t × speed`, and the fixture's live activity ([`FixtureSimulator`](crate::fixtures::FixtureSimulator)) is
//! stepped synchronously every `sim_every` seconds of video time. Scripted steps press keys,
//! type text, post messages as agents and queue simulated replies. Sends from the composer
//! are posted to the ephemeral fixture Board exactly as the live TUI posts them, so the
//! fixture's responders answer. The same script therefore always produces the same frames.
//!
//! Each distinct frame becomes one asciicast output event holding a full-screen redraw (24-bit
//! and named-palette SGR colors), so any asciicast player or rasterizer can replay it.
//!
//! [asciicast v2]: https://docs.asciinema.org/manual/asciicast/v2/

use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use ratatui::Terminal;
use ratatui::backend::{Backend, ClearType, TestBackend, WindowSize};
use ratatui::buffer::{Buffer, Cell};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};
use serde::Deserialize;

use super::app::{App, AppAction, HitRegions, ScriptEvent, parse_frame_size, parse_input_script};
use super::data::TuiDataLoader;
use super::dispatch_director_send;
use super::ui;
use crate::board::{Board, PostOptions};
use crate::config::board_db_path;
use crate::fixtures::FixtureWorkspace;

/// A recording script (JSON).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordScript {
    /// Terminal size, `<W>x<H>`.
    pub size: String,
    /// Frames per second of video time (default 30).
    #[serde(default = "default_fps")]
    pub fps: u32,
    /// Length of the recording, in seconds of video time.
    pub duration: f64,
    /// Seconds of TUI wall-clock time per second of video time (default 1). Raise it for a
    /// time-lapse of the Gantt and elapsed times.
    #[serde(default = "default_speed")]
    pub speed: f64,
    /// Seconds of video time between fixture simulator ticks (default 1.5, the live rate);
    /// `0` turns the simulator off.
    #[serde(default = "default_sim_every")]
    pub sim_every: f64,
    /// Characters per second for `type` steps (default 14).
    #[serde(default = "default_type_cps")]
    pub type_cps: f64,
    /// Scripted steps, in any order; each runs at its `at` (seconds of video time).
    #[serde(default)]
    pub steps: Vec<RecordStep>,
}

/// One scripted step: exactly one of `keys`, `type`, `post`, `reply` or `build`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordStep {
    pub at: f64,
    /// A `--keys` input script (keys and mouse tokens), applied at once.
    #[serde(default)]
    pub keys: Option<String>,
    /// Text typed one character at a time at `type_cps`.
    #[serde(default, rename = "type")]
    pub type_text: Option<String>,
    /// A message posted to the Board as `author`.
    #[serde(default)]
    pub post: Option<RecordPost>,
    /// The body of the next simulated reply in `channel`, replacing the generic fixture one.
    #[serde(default)]
    pub reply: Option<RecordReply>,
    /// A change to a build, as its lead would make it.
    #[serde(default)]
    pub build: Option<RecordBuild>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordPost {
    pub channel: String,
    pub author: String,
    pub body: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordReply {
    pub channel: String,
    pub body: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordBuild {
    pub slug: String,
    /// New status (e.g. `active`); leaving `blocked` clears the blocked reason.
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub stage: Option<String>,
    /// New pinned summary for the build's channel.
    #[serde(default)]
    pub pinned: Option<String>,
}

fn default_fps() -> u32 {
    30
}
fn default_speed() -> f64 {
    1.0
}
fn default_sim_every() -> f64 {
    1.5
}
fn default_type_cps() -> f64 {
    14.0
}

impl RecordScript {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read recording script {}", path.display()))?;
        let script: Self = serde_json::from_str(&raw)
            .with_context(|| format!("invalid recording script {}", path.display()))?;
        script.validate()?;
        Ok(script)
    }

    fn validate(&self) -> Result<()> {
        parse_frame_size(&self.size)?;
        if self.fps == 0 || self.fps > 120 {
            bail!("`fps` must be between 1 and 120");
        }
        if !(self.duration > 0.0 && self.duration <= 600.0) {
            bail!("`duration` must be between 0 and 600 seconds");
        }
        if self.speed.is_nan()
            || self.speed <= 0.0
            || self.sim_every.is_nan()
            || self.sim_every < 0.0
            || self.type_cps.is_nan()
            || self.type_cps <= 0.0
        {
            bail!("`speed` and `type_cps` must be positive and `sim_every` non-negative");
        }
        for step in &self.steps {
            let kinds = [
                step.keys.is_some(),
                step.type_text.is_some(),
                step.post.is_some(),
                step.reply.is_some(),
                step.build.is_some(),
            ];
            if kinds.iter().filter(|k| **k).count() != 1 {
                bail!(
                    "step at {}s must have exactly one of `keys`, `type`, `post`, `reply` or `build`",
                    step.at
                );
            }
            if let Some(keys) = &step.keys {
                parse_input_script(keys)?;
            }
        }
        Ok(())
    }
}

/// [`TestBackend`] that also remembers whether the frame left the cursor visible, so the
/// composer cursor appears in recordings.
struct RecordBackend {
    inner: TestBackend,
    cursor_visible: bool,
}

impl Backend for RecordBackend {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.inner.draw(content)
    }
    fn hide_cursor(&mut self) -> io::Result<()> {
        self.cursor_visible = false;
        self.inner.hide_cursor()
    }
    fn show_cursor(&mut self) -> io::Result<()> {
        self.cursor_visible = true;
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
        self.inner.flush()
    }
}

/// Records `script` against `ws` and writes an asciicast v2 file to `out`. `ws` must have
/// been created without its background simulator: the recording steps its own.
pub fn record_cast(
    ws: &FixtureWorkspace,
    script: &RecordScript,
    out: &mut dyn Write,
) -> Result<()> {
    let (width, height) = parse_frame_size(&script.size)?;
    let t0 = ws.now();
    let mut sim = (script.sim_every > 0.0).then(|| ws.simulator()).flatten();

    let mut loader = TuiDataLoader::new(ws.repo_root().to_path_buf());
    // No fixture label: recordings show the TUI as a user sees it.
    let mut app = App::new(None);
    app.truecolor = true;
    app.set_fixed_now(Some(t0));
    let base_instant = Instant::now();
    app.fixed_instant = Some(base_instant);
    app.apply_snapshot(loader.load_full(app.active_feed_load_target())?);

    let mut terminal = Terminal::new(RecordBackend {
        inner: TestBackend::new(width, height),
        cursor_visible: false,
    })?;

    let mut steps: Vec<&RecordStep> = script.steps.iter().collect();
    steps.sort_by(|a, b| a.at.total_cmp(&b.at));
    let mut steps = steps.into_iter().peekable();

    writeln!(
        out,
        "{}",
        serde_json::json!({
            "version": 2,
            "width": width,
            "height": height,
            "env": {"TERM": "xterm-256color"},
        })
    )?;

    let dt = 1.0 / f64::from(script.fps);
    let frames = (script.duration * f64::from(script.fps)).round() as u64;
    let mut next_sim = script.sim_every;
    let mut typing: std::collections::VecDeque<char> = Default::default();
    let mut typed_budget = 0.0_f64;
    let mut hits = HitRegions::default();
    let mut last_frame = String::new();

    for i in 0..=frames {
        let t = i as f64 * dt;
        let elapsed = Duration::from_secs_f64(t);
        let now = virtual_now(t0, t, script.speed);
        app.set_fixed_now(Some(now));
        let instant = base_instant + elapsed;
        app.fixed_instant = Some(instant);
        app.anim_elapsed = elapsed;

        let mut changed = false;
        if let Some(sim) = sim.as_mut() {
            while next_sim <= t + 1e-9 {
                sim.step();
                changed = true;
                next_sim += script.sim_every;
            }
        }

        while let Some(step) = steps.next_if(|s| s.at <= t + 1e-9) {
            if let Some(keys) = &step.keys {
                for ev in parse_input_script(keys)? {
                    let action = match ev {
                        ScriptEvent::Key(key) => app.handle_key(key),
                        ScriptEvent::Mouse(mouse) => app.handle_mouse(mouse, &hits),
                    };
                    changed |= apply_record_action(&mut app, &loader, action)?;
                }
            } else if let Some(text) = &step.type_text {
                typing.extend(text.chars());
            } else if let Some(post) = &step.post {
                let mut board = Board::open(&board_db_path(ws.repo_root()))?;
                board.post_message_with_options(
                    &post.channel,
                    None,
                    &post.author,
                    &post.body,
                    &[],
                    PostOptions {
                        suppress_lead_wake: true,
                        ..PostOptions::default()
                    },
                )?;
                changed = true;
            } else if let Some(build) = &step.build {
                apply_build_step(ws, build)?;
                changed = true;
            } else if let Some(reply) = &step.reply
                && let Some(sim) = sim.as_mut()
            {
                sim.script_reply(&reply.channel, &reply.body);
            }
        }

        if typing.is_empty() {
            typed_budget = 0.0;
        } else {
            typed_budget += script.type_cps * dt;
            while typed_budget >= 1.0
                && let Some(c) = typing.pop_front()
            {
                typed_budget -= 1.0;
                let action = app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
                changed |= apply_record_action(&mut app, &loader, action)?;
            }
        }

        if changed {
            ws.pin_timestamps(now)?;
            app.apply_snapshot(loader.load_full(app.active_feed_load_target())?);
        }

        app.expire_toast(instant);
        app.tick_autoscroll(&hits, instant);
        terminal.draw(|frame| {
            hits = ui::render(frame, &app);
        })?;
        app.sync_layout_metrics(&hits);
        if hits.selection_invalid {
            terminal.draw(|frame| {
                hits = ui::render(frame, &app);
            })?;
        }

        let backend = terminal.backend_mut();
        let cursor = backend
            .cursor_visible
            .then(|| backend.get_cursor_position().ok())
            .flatten();
        let frame = encode_frame(backend.inner.buffer(), cursor);
        if frame != last_frame {
            let data = if i == 0 {
                format!("\x1b[?25l\x1b[2J{frame}")
            } else {
                frame.clone()
            };
            writeln!(out, "{}", serde_json::json!([round_ms(t), "o", data]))?;
            last_frame = frame;
        }
    }
    // A final no-op event pins the cast's length to `duration`.
    writeln!(
        out,
        "{}",
        serde_json::json!([round_ms(script.duration), "o", ""])
    )?;
    out.flush()?;
    Ok(())
}

fn apply_build_step(ws: &FixtureWorkspace, step: &RecordBuild) -> Result<()> {
    let mut board = Board::open(&board_db_path(ws.repo_root()))?;
    let unblock = step.status.as_deref().is_some_and(|s| s != "blocked");
    board.update_build_fields(
        &step.slug,
        step.status.as_deref(),
        step.stage.as_deref(),
        None,
        unblock.then_some(None),
        None,
    )?;
    if let Some(pinned) = &step.pinned {
        let build = board
            .get_build_by_slug(&step.slug)?
            .with_context(|| format!("build not found: {}", step.slug))?;
        let ch = board.build_channel(&build)?;
        board.set_pinned_summary(&ch, pinned)?;
    }
    Ok(())
}

fn virtual_now(t0: DateTime<Utc>, t: f64, speed: f64) -> DateTime<Utc> {
    t0 + chrono::Duration::milliseconds((t * speed * 1000.0).round() as i64)
}

fn round_ms(t: f64) -> f64 {
    (t * 1000.0).round() / 1000.0
}

/// Applies an action like the live loop does, except that the OS clipboard and filesystem are
/// never touched. Sends post for real to the fixture Board. Returns true when the Board
/// should be reloaded.
fn apply_record_action(app: &mut App, loader: &TuiDataLoader, action: AppAction) -> Result<bool> {
    Ok(match action {
        AppAction::SelectionChanged => true,
        AppAction::SendDirectorMessage(draft) => dispatch_director_send(app, &draft, |d| {
            loader.post_director_message(&d.text, &d.attachments)
        }),
        AppAction::SendChannelMessage { channel_id, draft } => {
            match loader.post_channel_message(&channel_id, &draft.text, &draft.attachments) {
                Ok(_) => {
                    app.finish_channel_send(&channel_id, Ok(draft.attachments.len()));
                    true
                }
                Err(err) => {
                    app.finish_channel_send(&channel_id, Err(format!("{err:#}")));
                    false
                }
            }
        }
        AppAction::CopySelection { text } => {
            app.note_copy_simulated(&text);
            false
        }
        // Record mode posts for real, so it opens DMs for real too (synchronously).
        AppAction::OpenDm { peer } => {
            let id = loader.open_dm(&peer)?;
            app.focus_dm_channel(&id, &peer);
            true
        }
        AppAction::NewChat { runner, model } => {
            let (peer, id) = loader.new_chat(&runner, model.as_deref())?;
            app.chat_agents.insert(peer.clone(), (runner, model));
            app.focus_dm_channel(&id, &peer);
            true
        }
        AppAction::ArchiveDm { peer } => {
            let id = loader.archive_dm(&peer)?;
            app.dm_archive_pending.remove(&id);
            true
        }
        AppAction::Quit
        | AppAction::FileUpgradeTicket { .. }
        | AppAction::RequestRestartNow { .. }
        | AppAction::ReadClipboard { .. }
        | AppAction::IngestPath { .. }
        | AppAction::None => false,
    })
}

/// Encodes `buffer` as a full-screen ANSI redraw: one cursor move per row, SGR only on style
/// changes, then the cursor (shown at `cursor`, hidden otherwise).
pub(crate) fn encode_frame(buffer: &Buffer, cursor: Option<Position>) -> String {
    let area = buffer.area;
    let mut out = String::with_capacity(usize::from(area.width) * usize::from(area.height) * 2);
    for y in 0..area.height {
        let _ = write!(out, "\x1b[{};1H\x1b[0m", y + 1);
        let mut style: Option<(Color, Color, Modifier)> = None;
        let mut skip = 0usize;
        for x in 0..area.width {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            let Some(cell) = buffer.cell((x, y)) else {
                continue;
            };
            let current = (cell.fg, cell.bg, cell.modifier);
            if style != Some(current) {
                out.push_str(&sgr(cell.fg, cell.bg, cell.modifier));
                style = Some(current);
            }
            let symbol = cell.symbol();
            let w = ratatui::text::Span::raw(symbol).width();
            if w == 0 {
                out.push(' ');
            } else {
                out.push_str(symbol);
                skip = w - 1;
            }
        }
    }
    out.push_str("\x1b[0m");
    match cursor {
        Some(p) => {
            let _ = write!(out, "\x1b[{};{}H\x1b[?25h", p.y + 1, p.x + 1);
        }
        None => out.push_str("\x1b[?25l"),
    }
    out
}

fn sgr(fg: Color, bg: Color, modifier: Modifier) -> String {
    let mut codes: Vec<String> = vec!["0".to_string()];
    for (flag, code) in [
        (Modifier::BOLD, "1"),
        (Modifier::DIM, "2"),
        (Modifier::ITALIC, "3"),
        (Modifier::UNDERLINED, "4"),
        (Modifier::REVERSED, "7"),
        (Modifier::CROSSED_OUT, "9"),
    ] {
        if modifier.contains(flag) {
            codes.push(code.to_string());
        }
    }
    if let Some(code) = color_code(fg, false) {
        codes.push(code);
    }
    if let Some(code) = color_code(bg, true) {
        codes.push(code);
    }
    format!("\x1b[{}m", codes.join(";"))
}

fn color_code(color: Color, background: bool) -> Option<String> {
    let base: u8 = match color {
        Color::Reset => return None,
        Color::Black => 30,
        Color::Red => 31,
        Color::Green => 32,
        Color::Yellow => 33,
        Color::Blue => 34,
        Color::Magenta => 35,
        Color::Cyan => 36,
        Color::Gray => 37,
        Color::DarkGray => 90,
        Color::LightRed => 91,
        Color::LightGreen => 92,
        Color::LightYellow => 93,
        Color::LightBlue => 94,
        Color::LightMagenta => 95,
        Color::LightCyan => 96,
        Color::White => 97,
        Color::Rgb(r, g, b) => {
            return Some(format!(
                "{};2;{r};{g};{b}",
                if background { 48 } else { 38 }
            ));
        }
        Color::Indexed(n) => {
            return Some(format!("{};5;{n}", if background { 48 } else { 38 }));
        }
    };
    Some((base + if background { 10 } else { 0 }).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{FixtureScenario, fixture_fixed_now};
    use ratatui::style::Style;

    #[test]
    fn encode_frame_emits_sgr_on_style_changes_and_cursor() {
        let mut buf = Buffer::empty(ratatui::layout::Rect::new(0, 0, 4, 1));
        buf.set_string(0, 0, "ab", Style::default().fg(Color::Cyan));
        buf.set_string(2, 0, "c", Style::default().bg(Color::Rgb(1, 2, 3)));
        let s = encode_frame(&buf, Some(Position::new(3, 0)));
        assert_eq!(
            s,
            "\x1b[1;1H\x1b[0m\x1b[0;36mab\x1b[0;48;2;1;2;3mc\x1b[0m \x1b[0m\x1b[1;4H\x1b[?25h"
        );
    }

    #[test]
    fn script_requires_exactly_one_action_per_step() {
        let bad = r#"{"size":"80x24","duration":1,"steps":[{"at":0}]}"#;
        let script: RecordScript = serde_json::from_str(bad).unwrap();
        assert!(script.validate().is_err());
        let bad = r#"{"size":"80x24","duration":1,"steps":[{"at":0,"keys":"Tab","type":"x"}]}"#;
        let script: RecordScript = serde_json::from_str(bad).unwrap();
        assert!(script.validate().is_err());
    }

    fn record(script: &str) -> String {
        let ws = FixtureWorkspace::create_at(FixtureScenario::Showcase, false, fixture_fixed_now())
            .unwrap();
        let script: RecordScript = serde_json::from_str(script).unwrap();
        script.validate().unwrap();
        let mut out = Vec::new();
        record_cast(&ws, &script, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn recording_is_deterministic_and_typed_messages_get_scripted_replies() {
        let script = r##"{"size":"100x30","fps":10,"duration":6,"speed":10,"sim_every":0.5,
            "steps":[
              {"at":0.2,"keys":"Tab"},
              {"at":0.3,"type":"Ship it"},
              {"at":0.1,"reply":{"channel":"general","body":"On it, routing to T-7."}},
              {"at":1.5,"keys":"Enter"},
              {"at":2.0,"post":{"channel":"general","author":"lead:t-101-cache","body":"Cache warmed."}}
            ]}"##;
        let a = record(script);
        let b = record(script);
        assert_eq!(a, b, "same script, same cast");

        let mut lines = a.lines();
        let header: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(header["width"], 100);
        assert_eq!(header["height"], 30);
        let events: Vec<serde_json::Value> =
            lines.map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(events.len() > 5, "frames change over time");
        let last = events.iter().rev().find(|e| e[2] != "").unwrap()[2]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            !last.contains("FIXTURE"),
            "recordings hide the fixture label"
        );
        assert!(last.contains("Ship it"), "the typed message was posted");
        assert!(
            last.contains("On it, routing to T-7."),
            "scripted reply arrives"
        );
        assert!(last.contains("Cache warmed."), "scripted post arrives");
        assert_eq!(events.last().unwrap()[0], 6.0);
    }
}
