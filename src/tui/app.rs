//! Pure TUI application state, key-event handling, and headless flag parsers.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

use crate::board::{Build, BuildTelemetry, Message, Ticket, TurnRun};
use crate::stream::TurnStreamEvent;
use crate::supervisor::SupervisorLogEntry;

use super::data::{TuiBuildDetail, TuiChannelSummary, TuiDataSnapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Builds,
    Channels,
    Detail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetailTarget {
    Build(String),
    Channel(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    None,
    SelectionChanged,
    Quit,
}

#[derive(Debug, Clone)]
pub struct App {
    pub repo_name: String,
    pub base_branch: String,
    pub director_mode: String,
    pub builds: Vec<Build>,
    pub build_telemetry: BTreeMap<String, BuildTelemetry>,
    pub tickets: Vec<Ticket>,
    pub channels: Vec<TuiChannelSummary>,
    pub active_turn_runs: Vec<TurnRun>,
    pub pending_wake_count: usize,
    pub selected_channel_id: Option<String>,
    pub selected_channel_pinned_summary: Option<String>,
    pub selected_channel_messages: Vec<Message>,
    pub selected_build_detail: Option<TuiBuildDetail>,
    pub tailed_turn: Option<TurnRun>,
    pub live_events: Vec<TurnStreamEvent>,

    pub focus: FocusPane,
    pub detail_target: Option<DetailTarget>,
    pub selected_build: usize,
    pub selected_channel: usize,
    pub detail_scroll: u16,
    pub should_quit: bool,

    pub web_url: Option<String>,
    pub fixture_label: Option<String>,
    pub supervisor_logs: Vec<SupervisorLogEntry>,
    pub supervisor_stopped: bool,
    pub last_error: Option<String>,
}

impl App {
    pub fn new(web_url: Option<String>, fixture_label: Option<String>) -> Self {
        Self {
            repo_name: String::new(),
            base_branch: String::new(),
            director_mode: String::new(),
            builds: Vec::new(),
            build_telemetry: BTreeMap::new(),
            tickets: Vec::new(),
            channels: Vec::new(),
            active_turn_runs: Vec::new(),
            pending_wake_count: 0,
            selected_channel_id: None,
            selected_channel_pinned_summary: None,
            selected_channel_messages: Vec::new(),
            selected_build_detail: None,
            tailed_turn: None,
            live_events: Vec::new(),
            focus: FocusPane::Builds,
            detail_target: None,
            selected_build: 0,
            selected_channel: 0,
            detail_scroll: 0,
            should_quit: false,
            web_url,
            fixture_label,
            supervisor_logs: Vec::new(),
            supervisor_stopped: false,
            last_error: None,
        }
    }

    pub fn apply_snapshot(&mut self, snap: TuiDataSnapshot) {
        self.repo_name = snap.repo_name;
        self.base_branch = snap.base_branch;
        self.director_mode = snap.director_mode;
        self.builds = snap.builds;
        self.build_telemetry = snap.build_telemetry;
        self.tickets = snap.tickets;
        self.channels = snap.channels;
        self.active_turn_runs = snap.active_turn_runs;
        self.pending_wake_count = snap.pending_wake_count;
        self.selected_channel_id = snap.selected_channel_id;
        self.selected_channel_pinned_summary = snap.selected_channel_pinned_summary;
        self.selected_channel_messages = snap.selected_channel_messages;
        self.selected_build_detail = snap.selected_build_detail;
        self.tailed_turn = snap.tailed_turn;
        self.live_events = snap.live_events;

        // Safely clamp selection indices whenever list lengths shrink.
        if self.builds.is_empty() {
            self.selected_build = 0;
        } else if self.selected_build >= self.builds.len() {
            self.selected_build = self.builds.len() - 1;
        }

        if self.channels.is_empty() {
            self.selected_channel = 0;
        } else if self.selected_channel >= self.channels.len() {
            self.selected_channel = self.channels.len() - 1;
        }

        // Maintain a sensible default detail target.
        let target_valid = match &self.detail_target {
            Some(DetailTarget::Build(slug)) => self.builds.iter().any(|b| b.slug == *slug),
            Some(DetailTarget::Channel(id)) => self.channels.iter().any(|c| c.id == *id),
            None => false,
        };
        if !target_valid {
            if let Some(b) = self.builds.get(self.selected_build) {
                self.detail_target = Some(DetailTarget::Build(b.slug.clone()));
            } else if let Some(c) = self.channels.get(self.selected_channel) {
                self.detail_target = Some(DetailTarget::Channel(c.id.clone()));
            } else {
                self.detail_target = None;
            }
        }
    }

    pub fn apply_live_events(
        &mut self,
        tailed_turn: Option<TurnRun>,
        live_events: Vec<TurnStreamEvent>,
    ) {
        self.tailed_turn = tailed_turn;
        self.live_events = live_events;
    }

    pub fn selected_build_slug(&self) -> Option<&str> {
        match &self.detail_target {
            Some(DetailTarget::Build(slug)) => Some(slug.as_str()),
            Some(DetailTarget::Channel(_)) => None,
            None => self
                .builds
                .get(self.selected_build)
                .map(|b| b.slug.as_str()),
        }
    }

    pub fn selected_channel_for_load(&self) -> Option<&str> {
        match &self.detail_target {
            Some(DetailTarget::Channel(cid)) => Some(cid.as_str()),
            Some(DetailTarget::Build(_)) => None,
            None => None,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> AppAction {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            self.should_quit = true;
            return AppAction::Quit;
        }

        if key.modifiers.is_empty() && key.code == KeyCode::Char('q') {
            self.should_quit = true;
            return AppAction::Quit;
        }

        match key.code {
            KeyCode::Tab => {
                self.focus = match self.focus {
                    FocusPane::Builds => FocusPane::Channels,
                    FocusPane::Channels => FocusPane::Detail,
                    FocusPane::Detail => FocusPane::Builds,
                };
                AppAction::None
            }
            KeyCode::BackTab => {
                self.focus = match self.focus {
                    FocusPane::Builds => FocusPane::Detail,
                    FocusPane::Channels => FocusPane::Builds,
                    FocusPane::Detail => FocusPane::Channels,
                };
                AppAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_down(),
            KeyCode::Up | KeyCode::Char('k') => self.move_up(),
            KeyCode::PageDown => {
                if self.focus == FocusPane::Detail {
                    self.detail_scroll = self.detail_scroll.saturating_add(10);
                }
                AppAction::None
            }
            KeyCode::PageUp => {
                if self.focus == FocusPane::Detail {
                    self.detail_scroll = self.detail_scroll.saturating_sub(10);
                }
                AppAction::None
            }
            KeyCode::Enter => self.activate_selection(),
            _ => AppAction::None,
        }
    }

    fn move_down(&mut self) -> AppAction {
        match self.focus {
            FocusPane::Builds => {
                if self.builds.is_empty() {
                    return AppAction::None;
                }
                let next = (self.selected_build + 1).min(self.builds.len() - 1);
                if next != self.selected_build {
                    self.selected_build = next;
                    self.detail_scroll = 0;
                    self.detail_target = Some(DetailTarget::Build(self.builds[next].slug.clone()));
                    return AppAction::SelectionChanged;
                }
                AppAction::None
            }
            FocusPane::Channels => {
                if self.channels.is_empty() {
                    return AppAction::None;
                }
                let next = (self.selected_channel + 1).min(self.channels.len() - 1);
                if next != self.selected_channel {
                    self.selected_channel = next;
                    self.detail_scroll = 0;
                    self.detail_target =
                        Some(DetailTarget::Channel(self.channels[next].id.clone()));
                    return AppAction::SelectionChanged;
                }
                AppAction::None
            }
            FocusPane::Detail => {
                self.detail_scroll = self.detail_scroll.saturating_add(1);
                AppAction::None
            }
        }
    }

    fn move_up(&mut self) -> AppAction {
        match self.focus {
            FocusPane::Builds => {
                if self.builds.is_empty() || self.selected_build == 0 {
                    return AppAction::None;
                }
                self.selected_build -= 1;
                self.detail_scroll = 0;
                self.detail_target = Some(DetailTarget::Build(
                    self.builds[self.selected_build].slug.clone(),
                ));
                AppAction::SelectionChanged
            }
            FocusPane::Channels => {
                if self.channels.is_empty() || self.selected_channel == 0 {
                    return AppAction::None;
                }
                self.selected_channel -= 1;
                self.detail_scroll = 0;
                self.detail_target = Some(DetailTarget::Channel(
                    self.channels[self.selected_channel].id.clone(),
                ));
                AppAction::SelectionChanged
            }
            FocusPane::Detail => {
                self.detail_scroll = self.detail_scroll.saturating_sub(1);
                AppAction::None
            }
        }
    }

    fn activate_selection(&mut self) -> AppAction {
        match self.focus {
            FocusPane::Builds => {
                if let Some(b) = self.builds.get(self.selected_build) {
                    self.detail_target = Some(DetailTarget::Build(b.slug.clone()));
                    self.detail_scroll = 0;
                    self.focus = FocusPane::Detail;
                    return AppAction::SelectionChanged;
                }
                AppAction::None
            }
            FocusPane::Channels => {
                if let Some(c) = self.channels.get(self.selected_channel) {
                    self.detail_target = Some(DetailTarget::Channel(c.id.clone()));
                    self.detail_scroll = 0;
                    self.focus = FocusPane::Detail;
                    return AppAction::SelectionChanged;
                }
                AppAction::None
            }
            FocusPane::Detail => AppAction::None,
        }
    }
}

/// Parses a `<W>x<H>` terminal dimension string (case-insensitive `x`).
pub fn parse_frame_size(spec: &str) -> Result<(u16, u16)> {
    let trimmed = spec.trim();
    let Some((w_str, h_str)) = trimmed.split_once(['x', 'X']) else {
        bail!("invalid frame size `{spec}` (expected `<W>x<H>`, e.g. `120x40`)");
    };
    let width: u16 = w_str
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid frame width in `{spec}`"))?;
    let height: u16 = h_str
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid frame height in `{spec}`"))?;
    if width == 0 || height == 0 {
        bail!("frame size `{spec}` must have non-zero width and height");
    }
    Ok((width, height))
}

/// Parses a comma-separated sequence of key tokens (e.g. `"j,Enter,Tab,Ctrl+c"`) into [`KeyEvent`]s.
pub fn parse_key_sequence(spec: &str) -> Result<Vec<KeyEvent>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut events = Vec::new();
    for raw_token in trimmed.split(',') {
        let token = raw_token.trim();
        if token.is_empty() {
            bail!("empty key token in `--keys` sequence `{spec}`");
        }
        events.push(parse_single_key(token)?);
    }
    Ok(events)
}

fn make_key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

fn parse_single_key(token: &str) -> Result<KeyEvent> {
    let lower = token.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("ctrl+")
        .or_else(|| lower.strip_prefix("ctrl-"))
    {
        let mut chars = rest.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            return Ok(make_key(KeyCode::Char(ch), KeyModifiers::CONTROL));
        }
        bail!("unsupported Ctrl key token `{token}`");
    }
    if let Some(rest) = lower
        .strip_prefix("alt+")
        .or_else(|| lower.strip_prefix("alt-"))
    {
        let mut chars = rest.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            return Ok(make_key(KeyCode::Char(ch), KeyModifiers::ALT));
        }
        bail!("unsupported Alt key token `{token}`");
    }

    match lower.as_str() {
        "enter" | "return" => Ok(make_key(KeyCode::Enter, KeyModifiers::NONE)),
        "tab" => Ok(make_key(KeyCode::Tab, KeyModifiers::NONE)),
        "backtab" | "shift+tab" | "shift-tab" => {
            Ok(make_key(KeyCode::BackTab, KeyModifiers::SHIFT))
        }
        "esc" | "escape" => Ok(make_key(KeyCode::Esc, KeyModifiers::NONE)),
        "space" => Ok(make_key(KeyCode::Char(' '), KeyModifiers::NONE)),
        "backspace" => Ok(make_key(KeyCode::Backspace, KeyModifiers::NONE)),
        "up" => Ok(make_key(KeyCode::Up, KeyModifiers::NONE)),
        "down" => Ok(make_key(KeyCode::Down, KeyModifiers::NONE)),
        "left" => Ok(make_key(KeyCode::Left, KeyModifiers::NONE)),
        "right" => Ok(make_key(KeyCode::Right, KeyModifiers::NONE)),
        "home" => Ok(make_key(KeyCode::Home, KeyModifiers::NONE)),
        "end" => Ok(make_key(KeyCode::End, KeyModifiers::NONE)),
        "pageup" | "pgup" => Ok(make_key(KeyCode::PageUp, KeyModifiers::NONE)),
        "pagedown" | "pgdn" => Ok(make_key(KeyCode::PageDown, KeyModifiers::NONE)),
        _ => {
            let mut chars = token.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                Ok(make_key(KeyCode::Char(ch), KeyModifiers::NONE))
            } else {
                bail!("unknown key token `{token}`")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_frame_size_valid_and_invalid() {
        assert_eq!(parse_frame_size("120x40").unwrap(), (120, 40));
        assert_eq!(parse_frame_size("80X24").unwrap(), (80, 24));
        assert_eq!(parse_frame_size(" 100x30 ").unwrap(), (100, 30));

        for bad in [
            "", "0x40", "120x0", "0x0", "120", "120x", "x40", "bad", "-1x20",
        ] {
            assert!(
                parse_frame_size(bad).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn parse_key_sequence_valid_and_invalid() {
        let keys =
            parse_key_sequence("j,k,Enter,Tab,BackTab,Shift+Tab,Ctrl+c,Alt-x,Esc,Up,Down,PageDown")
                .unwrap();
        assert_eq!(keys.len(), 12);
        assert_eq!(keys[0].code, KeyCode::Char('j'));
        assert_eq!(keys[2].code, KeyCode::Enter);
        assert_eq!(keys[3].code, KeyCode::Tab);
        assert_eq!(keys[4].code, KeyCode::BackTab);
        assert_eq!(keys[5].code, KeyCode::BackTab);
        assert_eq!(keys[6].code, KeyCode::Char('c'));
        assert!(keys[6].modifiers.contains(KeyModifiers::CONTROL));
        assert_eq!(keys[7].code, KeyCode::Char('x'));
        assert!(keys[7].modifiers.contains(KeyModifiers::ALT));
        assert_eq!(keys[8].code, KeyCode::Esc);
        assert_eq!(keys[9].code, KeyCode::Up);
        assert_eq!(keys[10].code, KeyCode::Down);
        assert_eq!(keys[11].code, KeyCode::PageDown);

        assert!(parse_key_sequence("").unwrap().is_empty());
        assert!(parse_key_sequence("j,,k").is_err());
        assert!(parse_key_sequence("NotAKey").is_err());
        assert!(parse_key_sequence("Ctrl+long").is_err());
    }
}
