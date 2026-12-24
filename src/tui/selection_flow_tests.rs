//! End-to-end selection tests through real rendering: drag/click gestures against the hit
//! regions a frame produced, content changes between frames, auto-scroll, the toast, and
//! headless `--keys` replay.

use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::Modifier;

use super::app::{SELECTION_LOST, TOAST_LIFETIME, ToastKind};
use super::data::{AgentStreamPos, FeedLoadTarget};
use super::selection::{SelPhase, SelectPane, SelectableHit};
use super::*;
use crate::board::TurnRun;
use crate::fixtures::{FixtureScenario, FixtureWorkspace, fixture_fixed_now};
use crate::stream::TurnStreamEvent;

/// Rows above the first transcript line in the agent view.
const PRELUDE: u16 = 2;

fn turn(id: &str) -> TurnRun {
    TurnRun {
        id: id.to_string(),
        actor: "coder:sel".to_string(),
        started_at: "2026-01-01T12:00:00Z".to_string(),
        ..Default::default()
    }
}

fn raw_line(i: u64) -> String {
    format!("line {i:03} alpha beta")
}

fn raw_lines(range: std::ops::Range<u64>) -> Vec<String> {
    range.map(raw_line).collect()
}

fn pos(raw_start: u64, epoch: u32) -> AgentStreamPos {
    AgentStreamPos {
        events_base: 0,
        epoch,
        raw_start,
    }
}

/// An App showing the raw transcript of turn `t1` in the Channels view.
fn raw_app(lines: Vec<String>) -> App {
    let mut app = App::new(None);
    app.selected_feed = FeedLoadTarget::Agent("t1".to_string());
    app.dashboard_focus = crate::tui::app::DashboardFocus::Channel;
    app.agent_raw_mode = true;
    app.apply_agent_stream(Some(turn("t1")), Vec::new(), lines, pos(0, 0));
    app.fixed_instant = Some(Instant::now());
    app.view_epoch = 0;
    app.toast = None;
    app
}

struct Flow {
    app: App,
    term: Terminal<TestBackend>,
    hits: HitRegions,
    buf: Buffer,
}

impl Flow {
    fn new(app: App, w: u16, h: u16) -> Self {
        let mut f = Self {
            app,
            term: Terminal::new(TestBackend::new(w, h)).unwrap(),
            hits: HitRegions::default(),
            buf: Buffer::empty(Rect::new(0, 0, w, h)),
        };
        f.draw();
        f
    }

    fn draw(&mut self) {
        let mut hits = HitRegions::default();
        let app = &self.app;
        self.term
            .draw(|frame| {
                hits = ui::render(frame, app);
            })
            .unwrap();
        self.app.sync_layout_metrics(&hits);
        self.hits = hits;
        self.buf = self.term.backend().buffer().clone();
    }

    fn resize(&mut self, w: u16, h: u16) {
        self.term = Terminal::new(TestBackend::new(w, h)).unwrap();
        self.draw();
    }

    fn mouse(&mut self, kind: MouseEventKind, x: u16, y: u16) -> AppAction {
        self.app.handle_mouse(
            MouseEvent {
                kind,
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            },
            &self.hits,
        )
    }

    fn down(&mut self, x: u16, y: u16) -> AppAction {
        self.mouse(MouseEventKind::Down(MouseButton::Left), x, y)
    }

    fn drag_to(&mut self, x: u16, y: u16) -> AppAction {
        self.mouse(MouseEventKind::Drag(MouseButton::Left), x, y)
    }

    fn up(&mut self, x: u16, y: u16) -> AppAction {
        self.mouse(MouseEventKind::Up(MouseButton::Left), x, y)
    }

    fn click(&mut self, x: u16, y: u16) -> AppAction {
        self.down(x, y);
        self.up(x, y)
    }

    fn key(&mut self, code: KeyCode) -> AppAction {
        self.app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn feed_hit(&self) -> SelectableHit {
        self.hits
            .selectables
            .iter()
            .find(|h| matches!(h.pane, SelectPane::FeedView(_)))
            .expect("feed view is selectable")
            .clone()
    }

    /// Screen position of text cell `col` of transcript line `line` (rows below the agent
    /// view's two prelude rows, the meta line and its divider), with the pane at the top.
    fn at(&self, col: u16, line: u16) -> (u16, u16) {
        let tr = self.feed_hit().text_rect;
        (tr.x + col, tr.y + PRELUDE + line)
    }

    fn row_text(&self, y: u16) -> String {
        (0..self.buf.area.width)
            .map(|x| self.buf[(x, y)].symbol().to_string())
            .collect()
    }

    /// The text of reversed cells, one line per screen row that has any.
    fn reversed_text(&self) -> Vec<String> {
        let area = self.buf.area;
        (0..area.height)
            .filter_map(|y| {
                let s: String = (0..area.width)
                    .filter(|&x| self.buf[(x, y)].modifier.contains(Modifier::REVERSED))
                    .map(|x| self.buf[(x, y)].symbol().to_string())
                    .collect();
                (!s.is_empty()).then_some(s)
            })
            .collect()
    }

    /// Drag across the feed view from text cell `a` to text cell `b` and release.
    fn select(&mut self, a: (u16, u16), b: (u16, u16)) -> AppAction {
        let (x1, y1) = self.at(a.0, a.1);
        let (x2, y2) = self.at(b.0, b.1);
        self.down(x1, y1);
        self.drag_to(x2, y2);
        self.up(x2, y2)
    }

    fn set_raw(&mut self, lines: Vec<String>, p: AgentStreamPos) {
        let turn = self.app.loaded_agent_turn.clone();
        self.app.apply_agent_stream(turn, Vec::new(), lines, p);
    }
}

fn copied(action: AppAction) -> String {
    match action {
        AppAction::CopySelection { text } => text,
        other => panic!("expected a copy, got {other:?}"),
    }
}

fn is_done(app: &App) -> bool {
    app.text_selection
        .as_ref()
        .is_some_and(|s| matches!(s.phase, SelPhase::Done { .. }))
}

#[test]
fn drag_copies_the_rows_and_highlights_exactly_the_selection() {
    let mut f = Flow::new(raw_app(raw_lines(0..10)), 100, 30);
    let text = copied(f.select((5, 0), (8, 1)));
    // Trailing whitespace is trimmed from the copy, not from the highlight.
    assert_eq!(text, "000 alpha beta\nline 001");
    assert!(is_done(&f.app));
    f.draw();
    assert_eq!(f.reversed_text(), vec!["000 alpha beta", "line 001 "]);
    // The drag pinned the pane: it no longer follows new content.
    assert!(!f.app.feed_follow_bottom);
}

#[test]
fn appends_keep_the_selection_and_eviction_cancels_it() {
    // Rollover at the 300-line cap: appends keep the anchors; evicting one cancels.
    let mut f = Flow::new(raw_app(raw_lines(0..300)), 100, 30);
    f.app.feed_follow_bottom = false;
    f.app.feed_scroll = 0;
    f.draw();
    let text = copied(f.select((0, 3), (7, 4)));
    assert_eq!(text, "line 003 alpha beta\nline 004");
    // Rollover: one line in, one out; the selected rows survive.
    f.set_raw(raw_lines(1..301), pos(1, 0));
    f.draw();
    assert!(is_done(&f.app));
    assert_eq!(f.reversed_text(), vec!["line 003 alpha beta", "line 004"]);
    // Evicting the anchor row cancels silently (the selection was already copied).
    f.set_raw(raw_lines(4..304), pos(4, 0));
    f.draw();
    assert!(f.app.text_selection.is_none());
    assert!(f.app.toast.is_none());
    f.draw();
    assert!(f.reversed_text().is_empty());
}

#[test]
fn eviction_mid_drag_cancels_with_a_warning() {
    let mut f = Flow::new(raw_app(raw_lines(0..300)), 100, 30);
    f.app.feed_follow_bottom = false;
    f.app.feed_scroll = 0;
    f.draw();
    let (x1, y1) = f.at(0, 2);
    let (x2, y2) = f.at(4, 5);
    f.down(x1, y1);
    f.drag_to(x2, y2);
    assert!(f.app.text_selection.is_some());
    f.set_raw(raw_lines(3..303), pos(3, 0));
    f.draw();
    assert!(f.app.text_selection.is_none());
    assert!(f.app.mouse_press.is_none());
    assert_eq!(
        f.app.toast.as_ref().map(|t| t.kind.clone()),
        Some(ToastKind::Warn(SELECTION_LOST.to_string()))
    );
    // The release that follows copies nothing.
    assert_eq!(f.up(x2, y2), AppAction::None);
}

#[test]
fn event_rows_roll_over_like_raw_rows() {
    let ev = |i: u64| TurnStreamEvent::Text {
        text: format!("event {i:03}"),
        delta: false,
    };
    let evs = |r: std::ops::Range<u64>| r.map(ev).collect::<Vec<_>>();
    let mut app = raw_app(Vec::new());
    app.agent_raw_mode = false;
    app.apply_agent_stream(Some(turn("t1")), evs(0..300), Vec::new(), pos(0, 0));
    let mut f = Flow::new(app, 100, 30);
    f.app.feed_follow_bottom = false;
    f.app.feed_scroll = 0;
    f.draw();
    let text = copied(f.select((0, 2), (40, 2)));
    assert!(text.contains("event 001"), "{text:?}");
    let at = |base: u64| AgentStreamPos {
        events_base: base,
        epoch: 0,
        raw_start: 0,
    };
    f.app
        .apply_agent_stream(Some(turn("t1")), evs(1..301), Vec::new(), at(1));
    f.draw();
    assert!(is_done(&f.app), "append keeps the selection");
    f.app
        .apply_agent_stream(Some(turn("t1")), evs(2..302), Vec::new(), at(2));
    f.draw();
    assert!(f.app.text_selection.is_none(), "evicted anchor cancels");
}

/// An App showing the parsed event view of turn `t1`.
fn event_app(events: Vec<TurnStreamEvent>) -> App {
    let mut app = raw_app(Vec::new());
    app.agent_raw_mode = false;
    app.apply_agent_stream(Some(turn("t1")), events, Vec::new(), pos(0, 0));
    app
}

fn delta(text: &str) -> TurnStreamEvent {
    TurnStreamEvent::Text {
        text: text.to_string(),
        delta: true,
    }
}

#[test]
fn dragging_across_a_wrapped_event_copies_its_source_once() {
    let words: String = (0..40).map(|i| format!("word{i} ")).collect();
    let src = format!("{} final words", words.trim_end());
    let mut f = Flow::new(event_app(vec![delta(&src)]), 100, 30);
    let w = f.feed_hit().text_rect.width;
    // The block spans several rows: the wrapped first line and its tail.
    let rows = (0..10)
        .take_while(|&l| !f.row_text(f.at(0, l).1).trim_matches(['│', ' ']).is_empty())
        .count() as u16;
    assert!(rows >= 3, "{rows}");
    let text = copied(f.select((0, 0), (w - 1, rows - 1)));
    assert_eq!(text, src);
}

#[test]
fn selecting_a_tool_copies_only_its_visible_summary() {
    let edit = TurnStreamEvent::ToolCall {
        name: "Edit".to_string(),
        call_id: Some("toolu_1".to_string()),
        input: Some(serde_json::json!({
            "file_path": "src/a.rs",
            "old_string": "",
            "new_string": "    let x = 1;"
        })),
        summary: None,
    };
    let mut f = Flow::new(event_app(vec![edit]), 100, 30);
    let w = f.feed_hit().text_rect.width;
    let text = copied(f.select((0, 0), (w - 1, 0)));
    assert_eq!(text, "● Edit  src/a.rs");
}

#[test]
fn a_growing_coalesced_event_cancels_only_selections_anchored_in_it() {
    let earlier = TurnStreamEvent::Text {
        text: "earlier block".to_string(),
        delta: false,
    };
    // Mid-drag inside the growing last event: the drag is cancelled with a warning.
    let mut f = Flow::new(
        event_app(vec![earlier.clone(), delta("streaming answer")]),
        100,
        30,
    );
    let (x1, y1) = f.at(0, 2);
    let (x2, y2) = f.at(10, 2);
    f.down(x1, y1);
    f.drag_to(x2, y2);
    assert!(f.app.text_selection.is_some());
    f.app.apply_agent_stream(
        Some(turn("t1")),
        vec![earlier.clone(), delta("streaming answer grows")],
        Vec::new(),
        pos(0, 0),
    );
    f.draw();
    assert!(f.app.text_selection.is_none());
    assert_eq!(
        f.app.toast.as_ref().map(|t| t.kind.clone()),
        Some(ToastKind::Warn(SELECTION_LOST.to_string()))
    );

    // A selection on the earlier, unchanged event survives the growth.
    let mut f = Flow::new(
        event_app(vec![earlier.clone(), delta("streaming answer")]),
        100,
        30,
    );
    let text = copied(f.select((0, 0), (6, 0)));
    assert_eq!(text, "earlier");
    f.app.apply_agent_stream(
        Some(turn("t1")),
        vec![earlier, delta("streaming answer grows more")],
        Vec::new(),
        pos(0, 0),
    );
    f.draw();
    assert!(is_done(&f.app), "selection on an unchanged event survives");
    assert_eq!(f.reversed_text(), vec!["earlier"]);
}

#[test]
fn raw_toggle_still_renders_raw_rows() {
    let mut app = event_app(vec![delta("parsed answer")]);
    app.loaded_agent_raw_lines = vec!["out| {\"raw\":true}".to_string()];
    let mut f = Flow::new(app, 100, 30);
    assert!(f.row_text(f.at(0, 0).1).contains("parsed answer"));
    f.key(KeyCode::Char('r'));
    f.draw();
    assert!(f.app.agent_raw_mode);
    assert!(f.row_text(f.at(0, 0).1).contains("out| {\"raw\":true}"));
    f.key(KeyCode::Char('r'));
    f.draw();
    assert!(f.row_text(f.at(0, 0).1).contains("parsed answer"));
}

#[test]
fn rewrites_growth_turn_changes_truncation_and_resize_cancel() {
    let setup = || {
        let mut f = Flow::new(raw_app(raw_lines(0..10)), 100, 30);
        copied(f.select((0, 8), (5, 9)));
        assert!(is_done(&f.app));
        f
    };
    // A rewritten row.
    let mut f = setup();
    let mut lines = raw_lines(0..10);
    lines[8] = "line 008 rewritten".into();
    f.set_raw(lines, pos(0, 0));
    f.draw();
    assert!(f.app.text_selection.is_none(), "rewrite");
    // A growing last raw line (a partial line that keeps streaming).
    let mut f = setup();
    let mut lines = raw_lines(0..10);
    lines[9].push_str(" gamma");
    f.set_raw(lines, pos(0, 0));
    f.draw();
    assert!(f.app.text_selection.is_none(), "growing raw line");
    // Turn change.
    let mut f = setup();
    f.app
        .apply_agent_stream(Some(turn("t2")), Vec::new(), raw_lines(0..10), pos(0, 0));
    f.draw();
    assert!(f.app.text_selection.is_none(), "turn change");
    // Truncation (transcript epoch bump) with identical text.
    let mut f = setup();
    f.set_raw(raw_lines(0..10), pos(0, 1));
    f.draw();
    assert!(f.app.text_selection.is_none(), "truncation");
    // Resize.
    let mut f = setup();
    f.resize(90, 30);
    assert!(f.app.text_selection.is_none(), "resize");
    // A no-op refresh keeps it.
    let mut f = setup();
    f.set_raw(raw_lines(0..10), pos(0, 0));
    f.draw();
    assert!(is_done(&f.app), "identical refresh");
}

#[test]
fn threshold_confinement_non_selectable_presses_and_esc() {
    let mut f = Flow::new(raw_app(raw_lines(0..10)), 100, 30);
    // A drag that never leaves the press cell is a click, not a selection.
    let (x, y) = f.at(2, 2);
    f.down(x, y);
    f.drag_to(x, y);
    assert!(f.app.text_selection.is_none());
    assert_eq!(f.up(x, y), AppAction::None);
    // One cell is enough.
    f.down(x, y);
    f.drag_to(x + 1, y);
    assert!(f.app.text_selection.is_some());
    // Dragging outside the pane sideways stays confined to its text.
    let hit = f.feed_hit();
    f.drag_to(hit.text_rect.right() + 5, y);
    let text = copied(f.up(hit.text_rect.right() + 5, y));
    assert_eq!(text, "ne 002 alpha beta");
    // A press outside every selectable pane clears and starts nothing.
    f.draw();
    f.down(0, 0);
    assert!(f.app.text_selection.is_none());
    f.drag_to(5, 0);
    assert!(f.app.text_selection.is_none());
    f.up(5, 0);
    // Esc clears a finished selection.
    f.draw();
    copied(f.select((0, 3), (4, 3)));
    assert!(is_done(&f.app));
    f.key(KeyCode::Esc);
    assert!(f.app.text_selection.is_none());
    // Any key cancels a drag in progress.
    f.draw();
    let (x, y) = f.at(0, 4);
    f.down(x, y);
    f.drag_to(x + 3, y);
    f.key(KeyCode::Char('j'));
    assert!(f.app.text_selection.is_none());
    assert_eq!(f.up(x + 3, y), AppAction::None);
}

#[test]
fn double_click_selects_a_word_and_triple_click_a_line() {
    let mut f = Flow::new(raw_app(raw_lines(0..10)), 100, 30);
    let (x, y) = f.at(10, 3); // inside "alpha"
    assert_eq!(f.click(x, y), AppAction::None);
    assert_eq!(copied(f.click(x, y)), "alpha");
    assert_eq!(copied(f.click(x, y)), "line 003 alpha beta");
    // A fourth click starts over.
    assert_eq!(f.click(x, y), AppAction::None);
    assert!(f.app.text_selection.is_none());
    // Moving to another row resets the count.
    f.click(x, y);
    let (x2, y2) = f.at(10, 4);
    assert_eq!(f.click(x2, y2), AppAction::None);
    assert_eq!(copied(f.click(x2, y2)), "alpha");
    // A view change between clicks resets it too.
    f.click(x, y);
    f.app.bump_view_epoch();
    f.draw();
    assert_eq!(f.click(x, y), AppAction::None);
    // Clicks past the click window reset it.
    let t = f.app.fixed_instant.unwrap();
    f.click(x, y);
    f.app.fixed_instant = Some(t + Duration::from_secs(2));
    assert_eq!(f.click(x, y), AppAction::None);
}

#[test]
fn dragging_past_an_edge_autoscrolls_and_copies_the_scrolled_rows() {
    let mut f = Flow::new(raw_app(raw_lines(0..100)), 100, 30);
    assert!(f.app.feed_follow_bottom);
    f.app.feed_follow_bottom = false;
    f.app.feed_scroll = 40;
    f.draw();
    let hit = f.feed_hit();
    let old_top = f.app.pane_top(&hit.pane, hit.max_scroll);
    assert_eq!(old_top, 40);
    let h = hit.text_rect.height;
    let below = hit.text_rect.bottom() + 2;
    // Press on the last visible row (`at` counts from the top of the pane's text).
    let (x, y) = (hit.text_rect.x, hit.text_rect.bottom() - 1);
    let pressed_line = old_top + h as usize - 1 - PRELUDE as usize;
    f.down(x, y);
    // One input batch (no redraw between events): each step uses the live scroll.
    f.drag_to(x, below);
    f.drag_to(x, below);
    assert_eq!(f.app.pane_top(&hit.pane, hit.max_scroll), old_top + 2);
    assert!(f.app.autoscroll.is_some());
    // The timer keeps scrolling while the pointer stays past the edge.
    let t = f.app.fixed_instant.unwrap();
    f.app
        .tick_autoscroll(&f.hits, t + Duration::from_millis(10));
    assert_eq!(
        f.app.pane_top(&hit.pane, hit.max_scroll),
        old_top + 2,
        "rate"
    );
    f.app
        .tick_autoscroll(&f.hits, t + Duration::from_millis(60));
    let top = f.app.pane_top(&hit.pane, hit.max_scroll);
    assert_eq!(top, old_top + 3);
    let text = copied(f.up(x, below));
    // From the pressed line through column 0 of the new bottom row (head inclusive).
    let head_line = top + h as usize - 1 - PRELUDE as usize;
    assert_eq!(head_line, pressed_line + 3);
    let expected: Vec<String> = (pressed_line..head_line)
        .map(|i| raw_line(i as u64))
        .chain(["l".to_string()])
        .collect();
    assert_eq!(text, expected.join("\n"));
    assert!(f.app.autoscroll.is_none());
    assert!(!f.app.feed_follow_bottom);

    // The top edge mirrors it and clamps at 0.
    f.app.feed_scroll = 1;
    f.draw();
    let hit = f.feed_hit();
    let (x, y) = f.at(0, 2);
    f.down(x, y);
    f.drag_to(x, hit.text_rect.y - 1);
    f.drag_to(x, hit.text_rect.y - 1);
    f.drag_to(x, hit.text_rect.y - 1);
    assert_eq!(f.app.pane_top(&hit.pane, hit.max_scroll), 0);
    let text = copied(f.up(x, hit.text_rect.y - 1));
    assert!(
        text.starts_with("@") || text.contains(&raw_line(0)),
        "{text:?}"
    );
}

/// The text of a drag from column 0 of `from` through column 0 of `head` (inclusive).
fn rows_through_head(from: usize, head: usize) -> String {
    (from..head)
        .map(|i| raw_line(i as u64))
        .chain(["l".to_string()])
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn drag_started_at_max_scroll_stays_pinned_while_content_is_appended() {
    let mut f = Flow::new(raw_app(raw_lines(0..100)), 100, 30);
    assert!(f.app.feed_follow_bottom);
    let hit = f.feed_hit();
    let max = hit.max_scroll as usize;
    assert_eq!(f.app.pane_top(&hit.pane, hit.max_scroll), max);
    let h = hit.text_rect.height as usize;
    let (x, below) = (hit.text_rect.x, hit.text_rect.bottom() + 2);
    let press_y = hit.text_rect.bottom() - 4;
    let pressed_line = max + (press_y - hit.text_rect.y) as usize - PRELUDE as usize;
    let edge_line = max + h - 1 - PRELUDE as usize;
    f.down(x, press_y);
    // Past the bottom edge at max: the edge steps must not resume following.
    f.drag_to(x, below);
    f.drag_to(x, below);
    assert!(
        !f.app.feed_follow_bottom,
        "a drag at the bottom pins the pane"
    );
    assert_eq!(f.app.pane_top(&hit.pane, hit.max_scroll), max);

    // Content arrives while the pointer is held past the edge.
    f.set_raw(raw_lines(0..110), pos(0, 0));
    f.draw();
    let hit = f.feed_hit();
    assert!(hit.max_scroll as usize > max);
    assert_eq!(
        f.app.pane_top(&hit.pane, hit.max_scroll),
        max,
        "appended content never moves a pinned pane"
    );
    assert!(!f.app.feed_follow_bottom);
    // A further drag event at the edge steps one row (the gesture, not the append).
    f.drag_to(x, below);
    assert_eq!(f.app.pane_top(&hit.pane, hit.max_scroll), max + 1);
    let text = copied(f.up(x, below));
    assert_eq!(text, rows_through_head(pressed_line, edge_line + 1));

    // After release the pane stays pinned and the selection stays put.
    f.set_raw(raw_lines(0..120), pos(0, 0));
    f.draw();
    let hit = f.feed_hit();
    assert_eq!(f.app.pane_top(&hit.pane, hit.max_scroll), max + 1);
    assert!(!f.app.feed_follow_bottom);
    assert!(is_done(&f.app));
    assert_eq!(f.app.autoscroll, None);
    assert_eq!(f.reversed_text().len(), edge_line + 1 - pressed_line + 1);
}

#[test]
fn drag_reaching_max_by_autoscroll_stays_pinned_while_content_is_appended() {
    let mut f = Flow::new(raw_app(raw_lines(0..100)), 100, 30);
    let max = f.feed_hit().max_scroll as usize;
    f.app.feed_follow_bottom = false;
    f.app.feed_scroll = (max - 2) as u16;
    f.draw();
    let hit = f.feed_hit();
    let h = hit.text_rect.height as usize;
    let (x, below) = (hit.text_rect.x, hit.text_rect.bottom() + 2);
    let press_y = hit.text_rect.bottom() - 4;
    let pressed_line = max - 2 + (press_y - hit.text_rect.y) as usize - PRELUDE as usize;
    f.down(x, press_y);
    // Two edge steps reach max; the timer then holds at max without re-following.
    f.drag_to(x, below);
    f.drag_to(x, below);
    assert_eq!(f.app.pane_top(&hit.pane, hit.max_scroll), max);
    let t = f.app.fixed_instant.unwrap();
    f.app
        .tick_autoscroll(&f.hits, t + Duration::from_millis(60));
    assert_eq!(f.app.pane_top(&hit.pane, hit.max_scroll), max);
    assert!(
        !f.app.feed_follow_bottom,
        "reaching max by drag never re-follows"
    );

    // Content arrives while held: the viewport stays until the next timer step, which
    // advances exactly one row.
    f.set_raw(raw_lines(0..110), pos(0, 0));
    f.draw();
    let hit = f.feed_hit();
    assert_eq!(f.app.pane_top(&hit.pane, hit.max_scroll), max);
    f.app
        .tick_autoscroll(&f.hits, t + Duration::from_millis(120));
    assert_eq!(f.app.pane_top(&hit.pane, hit.max_scroll), max + 1);
    assert!(!f.app.feed_follow_bottom);
    let edge_line = max + 1 + h - 1 - PRELUDE as usize;
    let text = copied(f.up(x, below));
    assert_eq!(text, rows_through_head(pressed_line, edge_line));

    // After release, appends never move the pane or the selection.
    f.set_raw(raw_lines(0..130), pos(0, 0));
    f.draw();
    let hit = f.feed_hit();
    assert_eq!(f.app.pane_top(&hit.pane, hit.max_scroll), max + 1);
    assert!(!f.app.feed_follow_bottom);
    assert!(is_done(&f.app));
    assert_eq!(f.reversed_text().len(), edge_line - pressed_line + 1);
}

#[test]
fn wheel_to_the_bottom_still_resumes_following_after_a_drag_pinned_it() {
    let mut f = Flow::new(raw_app(raw_lines(0..100)), 100, 30);
    let hit = f.feed_hit();
    let (x, below) = (hit.text_rect.x, hit.text_rect.bottom() + 2);
    f.down(x, hit.text_rect.bottom() - 4);
    f.drag_to(x, below);
    f.up(x, below);
    assert!(!f.app.feed_follow_bottom);
    // Wheel up off the bottom, then back down: reaching the bottom re-follows.
    let (wx, wy) = (hit.text_rect.x + 1, hit.text_rect.y + 3);
    f.mouse(MouseEventKind::ScrollUp, wx, wy);
    assert!(!f.app.feed_follow_bottom);
    f.draw();
    let hit = f.feed_hit();
    assert!(f.app.pane_top(&hit.pane, hit.max_scroll) < hit.max_scroll as usize);
    f.mouse(MouseEventKind::ScrollDown, wx, wy);
    assert!(
        f.app.feed_follow_bottom,
        "wheel to the bottom resumes following"
    );
    f.set_raw(raw_lines(0..110), pos(0, 0));
    f.draw();
    let hit = f.feed_hit();
    assert_eq!(
        f.app.pane_top(&hit.pane, hit.max_scroll),
        hit.max_scroll as usize
    );
}

#[test]
fn autoscroll_tick_after_eviction_cancels() {
    let mut f = Flow::new(raw_app(raw_lines(0..300)), 100, 30);
    f.app.feed_follow_bottom = false;
    f.app.feed_scroll = 0;
    f.draw();
    let hit = f.feed_hit();
    let (x, y) = f.at(0, 3);
    f.down(x, y);
    f.drag_to(x, hit.text_rect.bottom() + 1);
    assert!(f.app.autoscroll.is_some());
    f.set_raw(raw_lines(5..305), pos(5, 0));
    f.draw();
    let t = f.app.fixed_instant.unwrap();
    f.app
        .tick_autoscroll(&f.hits, t + Duration::from_millis(60));
    assert!(f.app.text_selection.is_none());
    assert!(f.app.autoscroll.is_none());
}

#[test]
fn toast_expires_and_sits_on_the_footer_clear_of_composers() {
    let fixture =
        FixtureWorkspace::create_at(FixtureScenario::Showcase, false, fixture_fixed_now()).unwrap();
    for w in [30u16, 40, 80, 160] {
        let mut loader = data::TuiDataLoader::new(fixture.repo_root().to_path_buf());
        let mut app = App::new(Some("showcase".to_string()));
        app.apply_snapshot(
            loader
                .load_full(Some(&FeedLoadTarget::Channel("general".into())))
                .unwrap(),
        );
        let t = Instant::now();
        app.fixed_instant = Some(t);
        for kind in [
            ToastKind::copied("hello world"),
            ToastKind::Warn("Copied via OSC 52 only (wl-copy failed)".into()),
        ] {
            app.show_toast(kind.clone(), t);
            let f = Flow::new(app, w, 30);
            let footer = f.buf.area.height - 1;
            let toast_cells: Vec<u16> = (0..w)
                .filter(|&x| {
                    f.buf[(x, footer)].modifier.contains(Modifier::REVERSED)
                        && f.buf[(x, footer)].modifier.contains(Modifier::BOLD)
                })
                .collect();
            if w >= 80 || kind.is_warn() {
                assert!(
                    !toast_cells.is_empty(),
                    "w={w} {kind:?}:\n{}",
                    f.row_text(footer)
                );
            }
            // Never in the right margin, and never over a composer input row.
            assert!(toast_cells.iter().all(|&x| x < w - 1));
            // The margin behind a shown toast is blank: no footer hint character peeks out.
            if !toast_cells.is_empty() {
                assert_eq!(
                    f.buf[(w - 1, footer)].symbol(),
                    " ",
                    "w={w} {kind:?}:\n{}",
                    f.row_text(footer)
                );
            }
            for geom in [&f.hits.modal_composer_geometry].into_iter().flatten() {
                let r = geom.inner_rect;
                assert!(footer < r.y || footer >= r.bottom(), "w={w}");
            }
            if w == 160 {
                let row = f.row_text(footer);
                assert!(row.contains(&kind.texts()[0]), "{row}");
            }
            app = f.app;
        }
        app.expire_toast(t + TOAST_LIFETIME - Duration::from_millis(1));
        assert!(app.toast.is_some());
        assert_eq!(
            app.toast_remaining(t + TOAST_LIFETIME - Duration::from_millis(1)),
            Some(Duration::from_millis(1))
        );
        app.expire_toast(t + TOAST_LIFETIME);
        assert!(app.toast.is_none());
    }
}

#[test]
fn toast_texts() {
    assert_eq!(ToastKind::copied("abc").texts()[0], "✓ Copied 3 chars");
    assert_eq!(ToastKind::copied("a").texts()[0], "✓ Copied 1 char");
    assert_eq!(ToastKind::copied("é😀").texts()[0], "✓ Copied 2 chars");
    assert_eq!(ToastKind::copied("a\nb\nc").texts()[0], "✓ Copied 3 lines");
    assert!(
        ToastKind::copied("abc")
            .texts()
            .contains(&"✓ Copied".to_string())
    );
}

/// Showcase Dashboard + the first link in a selectable pane.
fn showcase_flow() -> (FixtureWorkspace, Flow) {
    let fixture =
        FixtureWorkspace::create_at(FixtureScenario::Showcase, false, fixture_fixed_now()).unwrap();
    let mut loader = data::TuiDataLoader::new(fixture.repo_root().to_path_buf());
    let mut app = App::new(Some("showcase".to_string()));
    app.apply_snapshot(
        loader
            .load_full(Some(&FeedLoadTarget::Channel("general".into())))
            .unwrap(),
    );
    // The same clock as the fixture, so the Agents pane (and the layout below it) matches a
    // fixed-clock headless replay.
    app.set_fixed_now(Some(fixture_fixed_now()));
    app.fixed_instant = Some(Instant::now());
    let f = Flow::new(app, 160, 48);
    (fixture, f)
}

fn first_link(f: &Flow) -> (u16, u16) {
    let link = f
        .hits
        .ticket_links
        .iter()
        .find(|l| {
            f.hits
                .selectables
                .iter()
                .any(|h| h.pane_rect.contains(l.rect.as_position()))
        })
        .expect("a link inside a selectable pane");
    (link.rect.x, link.rect.y)
}

#[test]
fn a_link_opens_only_on_an_uninterrupted_release() {
    // Down + Up opens.
    let (_fx, mut f) = showcase_flow();
    let (x, y) = first_link(&f);
    assert_eq!(f.down(x, y), AppAction::None);
    assert!(!f.app.tickets_open);
    f.up(x, y);
    assert!(f.app.tickets_open, "release opens the link");

    // A key between press and release disarms it.
    let (_fx, mut f) = showcase_flow();
    let (x, y) = first_link(&f);
    f.down(x, y);
    f.key(KeyCode::Char('j'));
    f.up(x, y);
    assert!(!f.app.tickets_open, "key");

    // A tab switch between press and release disarms it.
    let (_fx, mut f) = showcase_flow();
    let (x, y) = first_link(&f);
    f.down(x, y);
    f.app.bump_view_epoch();
    f.draw();
    f.up(x, y);
    assert!(!f.app.tickets_open, "view change");

    // A drag that starts on a link selects instead of navigating.
    let (_fx, mut f) = showcase_flow();
    let (x, y) = first_link(&f);
    f.down(x, y);
    f.drag_to(x + 3, y);
    let action = f.up(x + 3, y);
    assert!(
        matches!(action, AppAction::CopySelection { .. }),
        "{action:?}"
    );
    assert!(!f.app.tickets_open);
}

#[test]
fn parse_input_script_mouse_tokens() {
    let ev = parse_input_script("click:3:4,j,DRAG:1:2:10:5").unwrap();
    let kinds: Vec<_> = ev
        .iter()
        .map(|e| match e {
            ScriptEvent::Mouse(m) => format!("{:?}@{},{}", m.kind, m.column, m.row),
            ScriptEvent::Key(k) => format!("{:?}", k.code),
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            "Down(Left)@3,4",
            "Up(Left)@3,4",
            "Char('j')",
            "Down(Left)@1,2",
            "Drag(Left)@10,5",
            "Up(Left)@10,5",
        ]
    );
    for bad in [
        "click:1",
        "click:a:b",
        "drag:1:2:3",
        "click:1:2:3",
        "click:-1:2",
    ] {
        assert!(parse_input_script(bad).is_err(), "{bad}");
    }
    assert!(parse_input_script("").unwrap().is_empty());
}

#[test]
fn headless_drag_shows_the_simulated_toast_and_highlight() {
    let now = fixture_fixed_now();
    let fixture = FixtureWorkspace::create_at(FixtureScenario::Showcase, false, now).unwrap();
    // Find a #general chat row to drag across.
    let (_fx, f) = showcase_flow();
    let chat = f
        .hits
        .selectables
        .iter()
        .find(|h| {
            h.pane
                == SelectPane::FeedView(crate::tui::selection::FeedViewKind::Channel(
                    "general".into(),
                ))
        })
        .expect("chat pane")
        .clone();
    let y = (chat.text_rect.y..chat.text_rect.bottom())
        .find(|&y| {
            let s: String = (chat.text_rect.x..chat.text_rect.right())
                .map(|x| f.buf[(x, y)].symbol().to_string())
                .collect();
            s.trim().len() > 12
        })
        .expect("a chat row with text");
    let (x1, x2) = (chat.text_rect.x, chat.text_rect.x + 9);
    let script = parse_input_script(&format!("drag:{x1}:{y}:{x2}:{y}")).unwrap();
    let buf = render_frame_to_buffer_at(
        fixture.repo_root(),
        160,
        48,
        &script,
        Some("showcase"),
        Some(now),
    )
    .unwrap();
    let last: String = (0..160)
        .map(|x| buf[(x, 47)].symbol().to_string())
        .collect();
    assert!(last.contains("✓ Copied"), "{last}");
    let reversed: Vec<(u16, u16)> = (0..48)
        .flat_map(|y| (0..160).map(move |x| (x, y)))
        .filter(|&(x, y)| y != 47 && buf[(x, y)].modifier.contains(Modifier::REVERSED))
        .collect();
    let expected: Vec<(u16, u16)> = (x1..=x2).map(|x| (x, y)).collect();
    // Trailing blank cells of the selected range are never highlighted beyond the text.
    assert!(!reversed.is_empty());
    assert!(
        reversed.iter().all(|c| expected.contains(c)),
        "{reversed:?}"
    );
}

#[test]
fn headless_rendering_never_builds_a_copy_worker() {
    // `apply_headless_action` simulates the copy: only the toast changes.
    let mut app = App::new(None);
    let mut loader = data::TuiDataLoader::new(std::env::temp_dir());
    app.fixed_instant = Some(Instant::now());
    let quit = apply_headless_action(
        &mut app,
        &mut loader,
        AppAction::CopySelection { text: "abc".into() },
    )
    .unwrap();
    assert!(!quit);
    assert_eq!(
        app.toast.as_ref().map(|t| t.kind.clone()),
        Some(ToastKind::copied("abc"))
    );
}

/// What a terminal would show for `bytes`: per cell, whether REVERSED/BOLD were active when
/// it was printed, plus every SGR emitted before the last printed character (the end-of-draw
/// reset trailer is excluded). Understands just what ratatui's crossterm backend writes
/// inside a frame: cursor moves (`CSI row;col H`), SGR (`CSI … m`) and UTF-8 text.
struct Emulated {
    cells: std::collections::HashMap<(u16, u16), (bool, bool)>,
    /// `(sgr params, reversed active when emitted)`.
    in_frame_sgrs: Vec<(String, bool)>,
}

fn emulate(bytes: &[u8]) -> Emulated {
    let text = std::str::from_utf8(bytes).expect("utf-8 terminal output");
    let (mut x, mut y) = (0u16, 0u16);
    let (mut rev, mut bold) = (false, false);
    let mut cells = std::collections::HashMap::new();
    let mut sgrs: Vec<(String, bool)> = Vec::new();
    let mut sgrs_at_last_print = 0;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.next_if_eq(&'[').is_none() {
                continue;
            }
            let mut params = String::new();
            let fin = loop {
                let ch = chars.next().expect("unterminated CSI");
                if ('\x40'..='\x7e').contains(&ch) {
                    break ch;
                }
                params.push(ch);
            };
            match fin {
                'H' => {
                    let mut it = params.split(';').map(|p| p.parse::<u16>().unwrap_or(1));
                    y = it.next().unwrap_or(1) - 1;
                    x = it.next().unwrap_or(1) - 1;
                }
                'm' => {
                    sgrs.push((params.clone(), rev));
                    for p in params.split(';') {
                        match p {
                            "" | "0" => (rev, bold) = (false, false),
                            "7" => rev = true,
                            "27" => rev = false,
                            "1" => bold = true,
                            "22" => bold = false,
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        let w = ratatui::text::Span::raw(c.to_string()).width() as u16;
        if w > 0 {
            cells.insert((x, y), (rev, bold));
            x += w;
            sgrs_at_last_print = sgrs.len();
        }
    }
    sgrs.truncate(sgrs_at_last_print);
    Emulated {
        cells,
        in_frame_sgrs: sgrs,
    }
}

/// True for an SGR that a color command produces: color parameters, or (as under
/// `NO_COLOR`, where crossterm writes empty color parameters) a bare/empty reset.
fn is_color_or_reset_sgr(params: &str) -> bool {
    params.split(';').any(|p| {
        matches!(p, "" | "0" | "38" | "48" | "39" | "49" | "58" | "59")
            || p.parse::<u16>()
                .is_ok_and(|n| (30..=37).contains(&n) || (40..=47).contains(&n) || n >= 90)
    })
}

/// A `Write` sink the test keeps a handle to after handing it to the backend.
#[derive(Clone, Default)]
struct SharedBytes(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

impl std::io::Write for SharedBytes {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Draws `app` through the live backend stack into bytes.
fn live_bytes(app: &App, w: u16, h: u16, strip_colors: bool) -> Vec<u8> {
    use ratatui::backend::CrosstermBackend;
    use ratatui::{TerminalOptions, Viewport};
    use terminal::ColorSafeBackend;
    let sink = SharedBytes::default();
    let backend = ColorSafeBackend::new(CrosstermBackend::new(sink.clone()), strip_colors);
    let mut term = Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, w, h)),
        },
    )
    .unwrap();
    term.draw(|frame| {
        ui::render(frame, app);
    })
    .unwrap();
    drop(term);
    sink.0.take()
}

#[test]
fn no_color_keeps_reverse_across_styled_spans_in_the_written_bytes() {
    // Drag across the #general row with the `t-105-observability-v2` code span and the next
    // row, then show the copy toast (green, REVERSED|BOLD).
    let (_fx, mut f) = showcase_flow();
    let chat = f
        .hits
        .selectables
        .iter()
        .find(|h| {
            h.pane
                == SelectPane::FeedView(crate::tui::selection::FeedViewKind::Channel(
                    "general".into(),
                ))
        })
        .expect("chat pane")
        .clone();
    let y = (chat.text_rect.y..chat.text_rect.bottom())
        .find(|&y| f.row_text(y).contains("t-105-observability-v2"))
        .expect("a chat row with the code span");
    let x2 = chat.text_rect.right() - 1;
    f.down(chat.text_rect.x, y);
    f.drag_to(x2, y + 1);
    let text = copied(f.up(x2, y + 1));
    assert!(text.contains("t-105-observability-v2"), "{text}");
    let t = f.app.fixed_instant.unwrap();
    f.app.show_toast(ToastKind::copied(&text), t);
    f.draw();
    let (w, h) = (f.buf.area.width, f.buf.area.height);
    let expected_reversed: Vec<(u16, u16)> = (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .filter(|&p| f.buf[p].modifier.contains(Modifier::REVERSED) && f.buf[p].symbol() != " ")
        .collect();
    assert!(expected_reversed.iter().any(|&(_, ry)| ry == y + 1));

    // Without stripping, the selection crosses a color change: under `NO_COLOR` crossterm
    // writes that as `ESC[;m`, which resets REVERSED mid-selection (the bug).
    let colored = emulate(&live_bytes(&f.app, w, h, false));
    assert!(
        colored
            .in_frame_sgrs
            .iter()
            .any(|(p, rev)| *rev && is_color_or_reset_sgr(p)),
        "scenario must cross a color change inside the selection"
    );

    let out = live_bytes(&f.app, w, h, true);
    let raw = String::from_utf8_lossy(&out);
    let shown = emulate(&out);
    assert!(!raw.contains("\x1b[;m"), "empty SGR reset in the frame");
    let bad: Vec<_> = shown
        .in_frame_sgrs
        .iter()
        .filter(|(p, _)| is_color_or_reset_sgr(p))
        .collect();
    assert!(bad.is_empty(), "color/reset SGRs inside the frame: {bad:?}");
    for p in &expected_reversed {
        assert_eq!(
            shown.cells.get(p).map(|c| c.0),
            Some(true),
            "cell {p:?} ({:?}) lost REVERSED",
            f.buf[*p].symbol()
        );
    }
    // The toast keeps REVERSED|BOLD across its whole label.
    let footer = h - 1;
    let toast: Vec<u16> = (0..w)
        .filter(|&x| {
            let m = f.buf[(x, footer)].modifier;
            m.contains(Modifier::REVERSED | Modifier::BOLD) && f.buf[(x, footer)].symbol() != " "
        })
        .collect();
    assert!(!toast.is_empty());
    for x in toast {
        assert_eq!(
            shown.cells.get(&(x, footer)),
            Some(&(true, true)),
            "toast x={x}"
        );
    }
}
