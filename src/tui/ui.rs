//! Pure `ratatui` Mission Control renderer shared by `CrosstermBackend` and `TestBackend`.
//!
//! Layout:
//! - Top header bar (1 line: product badge + ticket pipeline summary)
//! - Build mode (home screen): full-width Builds Gantt pane (integration branch tree +
//!   phase-colored timeline) above a responsive Director section (Briefing + `@director`
//!   chat with an inline auto-expanding composer)
//! - Full-screen Channels tab (`#channels` + running `@agents`, zero unread badges) toggled
//!   via `f` or `Enter`/double-click on a build

use std::time::Duration;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Padding, Paragraph};

use crate::board::{Build, Message, Ticket, TurnRun, external_agent_name, is_external_agent_actor};
use crate::runner_overrides::{
    compact_build_override_items, compact_overrides_summary, format_hold_line,
};
use crate::updates::RUNNING_VERSION;

use super::app::{
    App, BuildTreeRow, ChannelsFocus, FeedItem, FocusPane, HitRegions, LinkOwner, LinkTarget,
    ScreenTab, StatusTone, TicketLinkHit, TicketsFocus,
};
use super::attachments::layout_chips;
use super::composer::{Composer, ComposerGeometry};
use super::data::{
    ChannelReplyState, FeedLoadTarget, LoadedVerifyReceipt, TuiChannelSummary, build_channel_in,
    reply_responder_for_channel, sanitize_log_line,
};
use super::markdown::{self, LinkSeg, LinkedLines, MarkdownOptions, TICKET_LINK_HOVER_STYLE};
use super::palette::PulsePalette;
use super::selection::{
    self, BlockKey, FeedViewKind, RowMeta, SelectPane, SelectableHit, number_blocks,
};
use super::update::{UPDATE_MODAL_HINTS, UpdateBadge, UpdateButton, UpdateModalHits};

/// Minimum terminal width to render `#general` feed and Pinned side-by-side on Dashboard;
/// narrower terminals stack them vertically automatically.
const SIDE_BY_SIDE_MIN_WIDTH: u16 = 96;
/// Minimum channel pane width to render channel feed and Pinned side-by-side in Channels.
const FEED_SIDE_BY_SIDE_MIN_WIDTH: u16 = 72;
/// Below this width the Channels tab shows the list or the channel, not both.
const CHANNELS_SPLIT_MIN_WIDTH: u16 = 72;

pub fn render(frame: &mut Frame, app: &App) -> HitRegions {
    render_with_version(frame, app, RUNNING_VERSION)
}

/// [`render`] with the header's version passed in, so tests can render any version string.
pub(super) fn render_with_version(frame: &mut Frame, app: &App, version: &str) -> HitRegions {
    let mut hits = HitRegions::default();
    let area = frame.area();
    if area.width < 12 || area.height < 8 {
        return hits;
    }

    let [header, _, content, footer] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // top status bar + navigation tabs
            Constraint::Length(u16::from(area.height > 8)), // gap below the tabs
            Constraint::Min(6),    // active tab content
            Constraint::Length(1), // footer hints
        ])
        .areas(area);

    render_header(frame, header, app, &mut hits, version);
    match app.active_tab() {
        ScreenTab::Dashboard => render_body(frame, content, app, &mut hits),
        ScreenTab::Channels => render_channels_screen(frame, content, app, &mut hits),
        ScreenTab::Tickets => render_tickets_screen(frame, content, app, &mut hits),
    }
    apply_ticket_link_hover(frame, app, &hits);
    apply_text_selection(frame, app, &mut hits);
    render_update_modal(frame, area, app, &mut hits);
    render_dm_picker(frame, area, app, &mut hits);
    render_footer(frame, footer, app);
    render_toast(frame, footer, app);

    hits
}

/// Reverses the selected, visible, non-gutter cells of the current text selection (works on
/// 16-color and `NO_COLOR` terminals). A selection that no longer validates against this
/// frame is flagged so [`App::sync_layout_metrics`] cancels it.
fn apply_text_selection(frame: &mut Frame, app: &App, hits: &mut HitRegions) {
    let Some(sel) = &app.text_selection else {
        return;
    };
    let cells = match selection::validate(sel, &hits.selectables, app.view_epoch) {
        Some((hit, a, b)) => {
            let tr = hit.text_rect;
            let top = hit.scroll_top;
            selection::highlight_ranges(&hit.rows, &hit.meta, a, b, top..top + tr.height as usize)
                .into_iter()
                .filter_map(|(row, lo, hi)| {
                    let y = tr.y + (row - top) as u16;
                    let x = tr.x.saturating_add(lo);
                    let w = (hi - lo + 1).min(tr.right().saturating_sub(x));
                    (w > 0).then(|| Rect::new(x, y, w, 1))
                })
                .collect::<Vec<_>>()
        }
        None => {
            hits.selection_invalid = true;
            return;
        }
    };
    let buf = frame.buffer_mut();
    for rect in cells {
        buf.set_style(rect, Style::default().add_modifier(Modifier::REVERSED));
    }
}

/// Draws the copy toast right-aligned on the footer row (1-cell blank right margin), so it never
/// covers a composer input row. Falls back to a shorter text, then an ellipsized warning,
/// then nothing when the row is too narrow.
fn render_toast(frame: &mut Frame, area: Rect, app: &App) {
    let Some(toast) = &app.toast else {
        return;
    };
    let avail = (area.width as usize).saturating_sub(1);
    let fits = |t: &str| display_width(t) + 2 <= avail;
    let mut text = toast.kind.texts().into_iter().find(|t| fits(t));
    if text.is_none() && toast.kind.is_warn() && avail >= 8 {
        let full = toast.kind.texts().remove(0);
        text = Some(truncate_display_width(&full, avail - 2));
    }
    let Some(text) = text else {
        return;
    };
    let label = format!(" {text} ");
    let w = display_width(&label) as u16;
    let x = area.right().saturating_sub(1).saturating_sub(w);
    let color = if toast.kind.is_warn() {
        Color::Yellow
    } else {
        Color::Green
    };
    let style = Style::default()
        .fg(color)
        .add_modifier(Modifier::REVERSED | Modifier::BOLD);
    let rect = Rect::new(x, area.y, w, 1);
    // Clear through the right margin too, so the footer hint never peeks out past the toast.
    let behind = Rect::new(x, area.y, area.right().saturating_sub(x), 1);
    frame.render_widget(ratatui::widgets::Clear, behind);
    frame.render_widget(Paragraph::new(Line::from(Span::styled(label, style))), rect);
}

/// Patches the hover style over every rect of the ticket link under the hovered position,
/// when that link belongs to the surface still on screen.
fn apply_ticket_link_hover(frame: &mut Frame, app: &App, hits: &HitRegions) {
    let Some((owner, pos)) = app.hovered_ticket_link.as_ref() else {
        return;
    };
    if app.link_owner().as_ref() != Some(owner) {
        return;
    }
    let Some(group) = hits
        .ticket_links
        .iter()
        .find(|h| h.owner == *owner && h.rect.contains(*pos))
        .map(|h| h.group)
    else {
        return;
    };
    let buf = frame.buffer_mut();
    for hit in hits.ticket_links.iter().filter(|h| h.group == group) {
        buf.set_style(hit.rect, TICKET_LINK_HOVER_STYLE);
    }
}

/// Top-bar style of each update badge state.
fn update_badge_style(badge: &UpdateBadge) -> Style {
    match badge {
        UpdateBadge::Available { .. } => Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
        UpdateBadge::Upgrading { .. } => Style::default().fg(Color::Cyan),
        UpdateBadge::Restart { .. } => Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
        UpdateBadge::Restarting | UpdateBadge::RestartPending => Style::default().fg(Color::Yellow),
    }
}

/// The product name at the top-left of the header, followed by the muted running version.
const HEADER_PRODUCT: &str = "Autobuild";

/// Gap between the header title (`Autobuild <version>`) and the update badge.
const UPDATE_BADGE_GAP: &str = "  ";

/// The top-right navigation tabs, in order (`1`/`2`/`3` jump to them).
const HEADER_TABS: [(ScreenTab, &str); 3] = [
    (ScreenTab::Dashboard, "Dashboard"),
    (ScreenTab::Tickets, "Tickets"),
    (ScreenTab::Channels, "Channels"),
];

/// Width of the tabs (` Dashboard   Tickets   Channels `), whatever their state: each label
/// is padded by a cell on both sides and the tabs are one cell apart.
fn header_tabs_width() -> usize {
    HEADER_TABS
        .iter()
        .map(|(_, label)| display_width(label) + 2)
        .sum::<usize>()
        + HEADER_TABS.len()
        - 1
}

/// The header's left side under width pressure: `(version suffix, fixture badge)` to show after
/// `Autobuild`. The `[FIXTURE: …]` badge goes first, then the ` <version>` suffix, so the
/// navigation tabs stay whole.
fn header_left_parts(
    version: &str,
    fixture: Option<&str>,
    total_w: usize,
) -> (Option<String>, Option<String>) {
    let fits = |left: usize| total_w >= left + header_tabs_width() + 2;
    let product_w = display_width(HEADER_PRODUCT);
    let suffix = (!version.is_empty()).then(|| format!(" {version}"));
    let suffix_w = suffix.as_deref().map_or(0, display_width);
    let badge = fixture.map(|f| format!(" [FIXTURE: {f}]"));
    match (suffix, badge) {
        (suffix, Some(badge)) if fits(product_w + suffix_w + display_width(&badge)) => {
            (suffix, Some(badge))
        }
        (Some(suffix), _) if fits(product_w + suffix_w) => (Some(suffix), None),
        _ => (None, None),
    }
}

fn render_header(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions, version: &str) {
    let (version_suffix, fixture_badge) =
        header_left_parts(version, app.fixture_label.as_deref(), area.width as usize);
    let mut left_spans = vec![Span::styled(
        HEADER_PRODUCT,
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )];
    let title_w =
        display_width(HEADER_PRODUCT) + version_suffix.as_deref().map_or(0, display_width);
    if let Some(suffix) = version_suffix {
        left_spans.push(Span::styled(suffix, Style::default().fg(Color::DarkGray)));
    }
    // The update badge goes right after the title spans, never between `Autobuild` and its version.
    let title_spans = left_spans.len();

    if let Some(badge) = fixture_badge {
        left_spans.push(Span::styled(
            badge,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    // Top-right navigation tabs: `Dashboard` | `Tickets` | `Channels` (1/2/3 still jump)
    let active_tab = app.active_tab();
    let tab_defs = HEADER_TABS;

    let mut right_spans: Vec<Span> = Vec::new();
    let mut tab_offsets: Vec<(usize, usize, ScreenTab)> = Vec::new();
    let mut cursor_w: usize = 0;

    for (idx, &(tab, label)) in tab_defs.iter().enumerate() {
        if idx > 0 {
            right_spans.push(Span::raw(" "));
            cursor_w += 1;
        }
        let start = cursor_w;
        let text = format!(" {label} ");
        let seg_w = text.chars().count();
        if tab == active_tab {
            if app.tabs_focused {
                right_spans.push(Span::styled(
                    text,
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                right_spans.push(Span::raw(" "));
                right_spans.push(Span::styled(
                    label,
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                ));
                right_spans.push(Span::raw(" "));
            }
        } else if app.tabs_focused {
            right_spans.push(Span::styled(text, Style::default().fg(Color::White)));
        } else {
            right_spans.push(Span::styled(text, Style::default().fg(Color::DarkGray)));
        }
        cursor_w += seg_w;
        tab_offsets.push((start, seg_w, tab));
    }

    let mut left_len: usize = left_spans.iter().map(|s| display_width(&s.content)).sum();
    let right_len: usize = cursor_w;
    let total_w = area.width as usize;

    // The update badge sits right after `Autobuild <version>`, only when it fits beside the tabs with
    // the usual 2-cell gap; otherwise the header keeps exactly its badge-less layout.
    if let Some(badge) = app.update_badge() {
        let label = badge.label();
        let badge_w = display_width(UPDATE_BADGE_GAP) + display_width(&label);
        if total_w >= left_len + badge_w + right_len + 2 {
            let x = area
                .x
                .saturating_add((title_w + display_width(UPDATE_BADGE_GAP)) as u16);
            hits.update_badge = Some(Rect::new(x, area.y, display_width(&label) as u16, 1));
            left_spans.insert(title_spans, Span::raw(UPDATE_BADGE_GAP));
            left_spans.insert(
                title_spans + 1,
                Span::styled(label, update_badge_style(&badge)),
            );
            left_len += badge_w;
        }
    }

    let mut all_spans = left_spans;
    let right_start_x = if total_w >= left_len + right_len + 2 {
        let gap = total_w - left_len - right_len;
        all_spans.push(Span::raw(" ".repeat(gap)));
        all_spans.extend(right_spans);
        Some(area.x.saturating_add((left_len + gap) as u16))
    } else if total_w > left_len + 3 {
        all_spans.push(Span::raw("  "));
        all_spans.extend(right_spans);
        Some(area.x.saturating_add((left_len + 2) as u16))
    } else {
        None
    };

    if let Some(rx) = right_start_x {
        let max_x = area.x.saturating_add(area.width);
        for (rel_x, w, tab) in tab_offsets {
            let tx = rx.saturating_add(rel_x as u16);
            if tx < max_x {
                let rect = Rect {
                    x: tx,
                    y: area.y,
                    width: (w as u16).min(max_x.saturating_sub(tx)),
                    height: 1,
                };
                hits.tab_regions.push((rect, tab));
                if app.channels_open && tab == ScreenTab::Dashboard {
                    hits.back_to_builds = Some(rect);
                }
            }
        }
    }

    frame.render_widget(Paragraph::new(Line::from(all_spans)), area);
}

fn render_body(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    let agents_h = agents_pane_height(app, area);
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(agents_h), Constraint::Min(6)])
        .split(area);

    render_agents_pane(frame, split[0], app, hits);
    render_director_section(frame, split[1], app, hits);
}

/// Height of the Agents pane over a `content` area: borders, ruler and one line per row
/// (ticket rows and visible channel rows), at least 6 and at most half the area, always
/// leaving room below.
fn agents_pane_height(app: &App, content: Rect) -> u16 {
    let rows = app.visible_build_rows();
    let now = app.now();
    let bar_cols = gantt_bar_cols(content.width.saturating_sub(2) as usize);
    let window_secs = app.gantt_window_secs_for(&rows, now, bar_cols);
    let offset_secs = app.gantt_effective_offset_secs_for(&rows, now, bar_cols);
    let count = rows.len() + channel_activity_rows(app, window_secs, offset_secs, now).len();
    // borders (2) + ruler (1) + rows (the empty state takes one)
    let ideal = (3 + count.max(1)).min(u16::MAX as usize) as u16;
    let max_h = ((content.height as u32 * 50) / 100).max(6) as u16;
    ideal
        .clamp(6, max_h)
        .min(content.height.saturating_sub(8).max(5))
}

fn pane_border_style(focused: bool) -> Style {
    if focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn pane_block(title: String, focused: bool) -> Block<'static> {
    let border_style = pane_border_style(focused);
    let title_style = if focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };
    Block::default()
        .title(Span::styled(format!(" {title} "), title_style))
        .borders(Borders::ALL)
        .border_style(border_style)
}

fn put_border_cell(frame: &mut Frame, x: u16, y: u16, symbol: &str, style: Style) {
    if let Some(cell) = frame.buffer_mut().cell_mut(Position::new(x, y)) {
        cell.set_symbol(symbol).set_style(style);
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ScrollRenderMetrics {
    max_scroll: u16,
    lines_below: usize,
}

/// Paints right-aligned muted `hints` (joined by `" · "`) and/or a `↓ N lines` scroll-below
/// indicator (cyan `↓`, muted gray count/label) inline on a horizontal border row at `y`,
/// within `[span_x .. span_x + span_width)` and never left of `min_x`.
///
/// When `track_badge` is `Some(badge)`, returns the exact screen `Rect` where that hint token
/// was drawn (or `None` if it did not fit), so clickable badges stay aligned even alongside
/// `↓ N lines`.
#[allow(clippy::too_many_arguments)]
fn draw_bottom_border_items(
    frame: &mut Frame,
    y: u16,
    span_x: u16,
    span_width: u16,
    min_x: u16,
    hints: &[&str],
    track_badge: Option<&str>,
    lines_below: usize,
) -> Option<Rect> {
    let span_right = span_x.saturating_add(span_width);
    if min_x >= span_right {
        return None;
    }
    let available = span_right.saturating_sub(min_x) as usize;
    let scroll_suffix = (lines_below > 0).then(|| {
        if lines_below == 1 {
            " 1 line".to_string()
        } else {
            format!(" {lines_below} lines")
        }
    });

    // Choose the richest combination that fits cleanly without clipping corners or left tags.
    let mut chosen_hints: Vec<&str> = hints.to_vec();
    let total_width = |hs: &[&str], scroll: Option<&str>| -> usize {
        let mut w = 0usize;
        for (i, h) in hs.iter().enumerate() {
            if i > 0 {
                w += 3; // " · "
            }
            w += display_width(h);
        }
        if let Some(s) = scroll {
            if !hs.is_empty() {
                w += 3; // " · "
            }
            w += 1 + display_width(s); // "↓" + suffix
        }
        if w == 0 { 0 } else { w + 2 } // leading + trailing space
    };

    let mut chosen_scroll = scroll_suffix.as_deref();
    if total_width(&chosen_hints, chosen_scroll) > available {
        // First drop non-badge hints (e.g. "↑/↓ scroll", "↑/↓ select").
        chosen_hints.retain(|h| track_badge == Some(*h));
        if total_width(&chosen_hints, chosen_scroll) > available {
            // Next keep just the scroll indicator if present, else just the tracked badge.
            if chosen_scroll.is_some() {
                chosen_hints.clear();
                if total_width(&chosen_hints, chosen_scroll) > available {
                    chosen_scroll = None;
                }
            } else {
                chosen_hints.clear();
            }
        }
    }

    let total_w = total_width(&chosen_hints, chosen_scroll);
    if total_w == 0 || total_w > available {
        return None;
    }

    let muted_style = Style::default()
        .fg(Color::DarkGray)
        .remove_modifier(Modifier::BOLD);
    let arrow_style = Style::default()
        .fg(Color::Cyan)
        .remove_modifier(Modifier::BOLD);

    let mut x = span_right.saturating_sub(total_w as u16);
    let paint = |frame: &mut Frame, cursor_x: &mut u16, text: &str, style: Style| {
        for ch in text.chars() {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            put_border_cell(frame, *cursor_x, y, s, style);
            *cursor_x = cursor_x.saturating_add(display_width(s).max(1) as u16);
        }
    };

    paint(frame, &mut x, " ", muted_style);
    let mut badge_rect: Option<Rect> = None;
    for (i, h) in chosen_hints.iter().enumerate() {
        if i > 0 {
            paint(frame, &mut x, " · ", muted_style);
        }
        let item_x = x;
        paint(frame, &mut x, h, muted_style);
        if track_badge == Some(*h) {
            badge_rect = Some(Rect::new(item_x, y, x.saturating_sub(item_x), 1));
        }
    }
    if let Some(suffix) = chosen_scroll {
        if !chosen_hints.is_empty() {
            paint(frame, &mut x, " · ", muted_style);
        }
        paint(frame, &mut x, "↓", arrow_style);
        paint(frame, &mut x, suffix, muted_style);
    }
    paint(frame, &mut x, " ", muted_style);
    badge_rect
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GanttPhase {
    Plan,
    Review,
    Code,
    Test,
    Lead,
}

impl GanttPhase {
    fn from_actor(actor: &str) -> Self {
        let role = actor.split(':').next().unwrap_or(actor);
        match role {
            "planner" => Self::Plan,
            "plan-reviewer" | "code-reviewer" => Self::Review,
            "coder" | "reconciler" => Self::Code,
            "tester" => Self::Test,
            _ => Self::Lead,
        }
    }

    fn color(self) -> Color {
        match self {
            Self::Plan => Color::Cyan,
            Self::Review => Color::Magenta,
            Self::Code => Color::Blue,
            Self::Test => Color::Green,
            Self::Lead => Color::LightCyan,
        }
    }

    fn dark_tint(self) -> Color {
        match self {
            Self::Plan => Color::Rgb(30, 50, 52),
            Self::Review => Color::Rgb(50, 36, 56),
            Self::Code => Color::Rgb(32, 44, 62),
            Self::Test => Color::Rgb(34, 52, 38),
            Self::Lead => Color::Rgb(30, 48, 52),
        }
    }

    fn full_label(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Review => "review",
            Self::Code => "code",
            Self::Test => "test",
            Self::Lead => "lead",
        }
    }

    fn short_label(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Review => "rev",
            Self::Code => "code",
            Self::Test => "test",
            Self::Lead => "lead",
        }
    }

    fn pick_label(self, budget: usize) -> Option<&'static str> {
        let full = self.full_label();
        let short = self.short_label();
        if budget >= full.len() {
            Some(full)
        } else if budget >= short.len() {
            Some(short)
        } else {
            None
        }
    }
}

fn parse_rfc3339_utc(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn earliest_build_time(app: &App, b: &Build) -> Option<DateTime<Utc>> {
    let mut earliest = parse_rfc3339_utc(&b.created_at);
    if let Some(turns) = app.build_turn_runs.get(&b.id)
        && let Some(first) = turns.first()
        && let Some(started) = parse_rfc3339_utc(&first.started_at)
    {
        earliest = Some(match earliest {
            Some(prev) => prev.min(started),
            None => started,
        });
    }
    earliest
}

fn format_axis_duration(secs: i64) -> String {
    if secs <= 0 {
        "0m".to_string()
    } else if secs < 60 {
        format!("{secs}s")
    } else if secs % 3600 == 0 {
        format!("{}h", secs / 3600)
    } else if secs >= 3600 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}m", secs / 60)
    }
}

/// `"▸ "` (2) + slug + `" "` + status + `" "`.
fn gantt_prefix_width(slug_w: usize, status_w: usize) -> usize {
    2 + slug_w + 1 + status_w + 1
}

/// Timeline columns in a Builds pane whose inner width is `inner_w`.
fn gantt_bar_cols(inner_w: usize) -> usize {
    let (slug_w, status_w) = gantt_label_columns(inner_w);
    inner_w
        .saturating_sub(gantt_prefix_width(slug_w, status_w))
        .max(8)
}

fn render_agents_pane(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    hits.agents_pane = Some(area);
    let focused = app.agents_pane_focused();
    let rows = app.visible_build_rows();
    let now = app.now();
    // The bar width is fixed by the pane, so the window can fit it before anything is drawn.
    let bar_cols = gantt_bar_cols(area.width.saturating_sub(2) as usize);
    let window_secs = app.gantt_window_secs_for(&rows, now, bar_cols);
    let offset_secs = app.gantt_effective_offset_secs_for(&rows, now, bar_cols);
    hits.gantt_bar_cols = bar_cols;

    let active_tickets = app
        .tickets
        .iter()
        .filter(|t| t.status == "in_progress")
        .count();
    let queued_tickets = app.tickets.iter().filter(|t| t.status == "ready").count();
    let triage_tickets = app.tickets.iter().filter(|t| t.status == "triage").count();

    let count_plain =
        format!("{active_tickets} active · {queued_tickets} queued · {triage_tickets} triage");
    let mut block = pane_block("Agents".to_string(), focused);
    if (area.width as usize) >= "Agents".len() + count_plain.chars().count() + 8 {
        let count_line = Line::from(vec![
            Span::raw(" "),
            Span::styled(
                format!("{active_tickets} active"),
                Style::default()
                    .fg(Color::White)
                    .remove_modifier(Modifier::BOLD),
            ),
            Span::styled(
                " · ",
                Style::default()
                    .fg(Color::DarkGray)
                    .remove_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{queued_tickets} queued"),
                Style::default()
                    .fg(if queued_tickets > 0 {
                        Color::Cyan
                    } else {
                        Color::DarkGray
                    })
                    .remove_modifier(Modifier::BOLD),
            ),
            Span::styled(
                " · ",
                Style::default()
                    .fg(Color::DarkGray)
                    .remove_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{triage_tickets} triage"),
                Style::default()
                    .fg(if triage_tickets > 0 {
                        Color::Yellow
                    } else {
                        Color::DarkGray
                    })
                    .remove_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
        ])
        .right_aligned();
        block = block.title_top(count_line);
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 20 || inner.height < 2 {
        return;
    }

    // Adaptive column geometry: strictly BUILD + STATUS + full-width Gantt bar.
    let (slug_w, status_w) = gantt_label_columns(inner.width as usize);
    let prefix_w = gantt_prefix_width(slug_w, status_w);
    let bar_w = bar_cols;

    let mut lines: Vec<Line> = Vec::with_capacity(inner.height as usize);

    // 1. Time-axis ruler aligned to the exact Gantt column start (right=NOW unless scrolled)
    lines.push(build_ruler_line(
        prefix_w,
        bar_w,
        window_secs,
        offset_secs,
        slug_w,
        status_w,
    ));

    // 2. One scrolled list: ticket rows, then channel rows (no divider).
    let channel_rows = channel_activity_rows(app, window_secs, offset_secs, now);
    let page = (inner.height as usize).saturating_sub(1).max(1);
    let total = rows.len() + channel_rows.len();
    let max_scroll = total.saturating_sub(page);
    let scroll = app.agents_scroll.min(max_scroll);
    hits.agents_max_scroll = max_scroll;
    hits.agents_page_rows = page;

    let mut rows_below = 0usize;
    if total == 0 {
        lines.push(Line::from(Span::styled(
            "  (no agents running — post in #general below)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        let end = total.min(scroll + page);
        rows_below = total - end;
        for (offset, idx) in (scroll..end).enumerate() {
            let screen_y = inner.y + 1 + offset as u16;
            if let Some(row) = rows.get(idx) {
                if let Some(cid) = build_channel_in(&app.channels, &row.build.id) {
                    hits.agents_rows.push((screen_y, cid));
                }
                let (line, toggle) = build_gantt_row(
                    app,
                    row,
                    slug_w,
                    status_w,
                    bar_w,
                    window_secs,
                    offset_secs,
                    now,
                );
                if let Some((dx, w)) = toggle {
                    hits.branch_toggles.push((
                        Rect::new(inner.x.saturating_add(dx), screen_y, w, 1),
                        row.build.slug.clone(),
                    ));
                }
                lines.push(line);
            } else if let Some(row) = channel_rows.get(idx - rows.len()) {
                hits.agents_rows.push((screen_y, row.id.clone()));
                lines.push(build_channel_gantt_row(
                    row,
                    slug_w,
                    status_w,
                    bar_w,
                    window_secs,
                    offset_secs,
                    now,
                ));
            }
        }
    }

    frame.render_widget(Paragraph::new(lines), inner);
    if rows_below > 0 && area.height >= 2 && area.width >= 4 {
        draw_bottom_border_items(
            frame,
            area.bottom() - 1,
            area.x.saturating_add(1),
            area.width.saturating_sub(2),
            area.x.saturating_add(1),
            &[],
            None,
            rows_below,
        );
    }
}

/// Width of the STATUS column at comfortable widths.
const GANTT_STATUS_W: usize = 11;
/// Below this inner width the STATUS column collapses to a one-cell status light.
const GANTT_COMPACT_BELOW: usize = 70;

/// `(BUILD, STATUS)` column widths for a Builds pane `total_w` cells wide. Wide panes get
/// fixed steps; narrow (portrait) panes collapse STATUS to a colored `●` and give the title
/// about two fifths of the width, so the timeline keeps roughly half the pane instead of a
/// sliver.
fn gantt_label_columns(total_w: usize) -> (usize, usize) {
    if total_w >= 150 {
        (40, GANTT_STATUS_W)
    } else if total_w >= 115 {
        (32, GANTT_STATUS_W)
    } else if total_w >= 90 {
        (26, GANTT_STATUS_W)
    } else if total_w >= GANTT_COMPACT_BELOW {
        (20, GANTT_STATUS_W)
    } else {
        ((total_w * 2 / 5).clamp(12, 24), 1)
    }
}

fn build_ruler_line(
    prefix_w: usize,
    bar_w: usize,
    window_secs: i64,
    offset_secs: i64,
    slug_w: usize,
    status_w: usize,
) -> Line<'static> {
    let status_head = if status_w < "STATUS".len() {
        ""
    } else {
        "STATUS"
    };
    let mut header = format!("  {:<slug_w$} {:<status_w$} ", "CHANNEL", status_head);
    let cur_len = header.chars().count();
    if cur_len < prefix_w {
        header.push_str(&" ".repeat(prefix_w - cur_len));
    }

    // Wall-clock axis ruler ending at NOW (or -offset when scrolled back in time)
    let mut ruler_chars: Vec<char> = vec!['─'; bar_w];
    if bar_w >= 36 {
        ruler_chars[bar_w / 3] = '┬';
        ruler_chars[(bar_w * 2) / 3] = '┬';
    }
    let l0 = format!("-{}", format_axis_duration(offset_secs + window_secs));
    let l1 = format!(
        "-{}",
        format_axis_duration(offset_secs + (window_secs * 2) / 3)
    );
    let l2 = format!("-{}", format_axis_duration(offset_secs + window_secs / 3));
    let l3 = if offset_secs == 0 {
        "NOW".to_string()
    } else {
        format!("-{}", format_axis_duration(offset_secs))
    };
    let labels = if bar_w >= 36 {
        vec![
            (0, l0),
            (bar_w / 3, l1),
            ((bar_w * 2) / 3, l2),
            (bar_w.saturating_sub(l3.len()), l3),
        ]
    } else {
        vec![(0, l0), (bar_w.saturating_sub(l3.len()), l3)]
    };

    for (pos, label) in labels {
        let chars: Vec<char> = label.chars().collect();
        if pos + chars.len() <= bar_w {
            for (i, ch) in chars.into_iter().enumerate() {
                ruler_chars[pos + i] = ch;
            }
        }
    }

    let ruler: String = ruler_chars.into_iter().collect();
    Line::from(vec![
        Span::styled(header, Style::default().fg(Color::DarkGray)),
        Span::styled(ruler, Style::default().fg(Color::DarkGray)),
    ])
}

/// One ticket row of the Agents pane, labelled by its build channel (ADR 029), plus the
/// `◈` toggle's `(x offset, width)` within the row when the build is an integration branch, so
/// the click rect can never drift from what is drawn.
#[allow(clippy::too_many_arguments)]
fn build_gantt_row(
    app: &App,
    row: &BuildTreeRow<'_>,
    slug_w: usize,
    status_w: usize,
    bar_w: usize,
    window_secs: i64,
    offset_secs: i64,
    now: DateTime<Utc>,
) -> (Line<'static>, Option<(u16, u16)>) {
    let b = row.build;
    let row_bg: Option<Color> = None;

    let apply_bg = |style: Style| style;

    // No row selection (ADR 029): the caret column stays blank.
    let pointer = "  ";
    let pointer_style = Style::default().fg(Color::DarkGray);

    // Build tree prefix + integration branch indicator `◈` + optional `(landed/total)` suffix
    let mut tree_prefix = String::new();
    if row.depth > 0 {
        for &has_more in &row.ancestor_has_more {
            tree_prefix.push_str(if has_more { "│ " } else { "  " });
        }
        tree_prefix.push_str(if row.is_last_sibling {
            "└─"
        } else {
            "├─"
        });
    }
    let branch_glyph = if row.is_integration_branch {
        if row.collapsed { "▸◈ " } else { "◈ " }
    } else {
        ""
    };
    let toggle = row.is_integration_branch.then(|| {
        (
            (display_width(pointer) + display_width(&tree_prefix)) as u16,
            display_width(branch_glyph.trim_end()) as u16,
        )
    });
    let count_suffix = if row.is_integration_branch {
        format!(" ({}/{})", row.landed_children, row.total_children)
    } else {
        String::new()
    };

    let mut reserved =
        display_width(&tree_prefix) + display_width(branch_glyph) + display_width(&count_suffix);
    // Labelled by the build's channel id (`#<slug>`, or `#build-<slug>` for legacy builds,
    // ADR 028), read from the channel record; `#<slug>` while no channel is loaded.
    let channel_label = format!(
        "#{}",
        build_channel_in(&app.channels, &b.id).unwrap_or_else(|| b.slug.clone())
    );
    let (label_id, label_text): (Option<&str>, &str) = (None, channel_label.as_str());
    // Compact `#42` PR suffix, only when the full label still fits beside it (the label never
    // loses text to the badge).
    let full_label_w = label_id.map_or(0, |t| display_width(t) + 1) + display_width(label_text);
    let pr_suffix = pr_badge(b).and_then(|(_, style)| {
        let text = match b.pr_number {
            Some(n) => format!(" #{n}"),
            None => " PR".to_string(),
        };
        (reserved + full_label_w + display_width(&text) <= slug_w).then_some((text, style))
    });
    if let Some((text, _)) = &pr_suffix {
        reserved += display_width(text);
    }
    let label_budget = slug_w.saturating_sub(reserved).max(6);
    let (id_part, rest_part) = fit_build_label(label_id, label_text, label_budget);
    let used = reserved + display_width(&id_part) + display_width(&rest_part);
    let label_pad = " ".repeat(slug_w.saturating_sub(used));

    let is_terminal = matches!(b.status.as_str(), "merged" | "aborted");
    let id_style = apply_bg(Style::default().fg(if is_terminal {
        Color::DarkGray
    } else {
        Color::Gray
    }));
    let slug_style = apply_bg(if is_terminal {
        Style::default().fg(Color::DarkGray)
    } else if row.is_integration_branch {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::White)
    });

    // Closed slot-ownership status vocabulary:
    // - For active running agents: circle `●` matches the agent's phase color while the text
    //   stays green (slot held).
    // - For all other states: text color encodes slot ownership / who owes the next move.
    let status = app.build_status_info(b, row.is_integration_branch);
    let status_style = match status.tone {
        StatusTone::Held => Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
        StatusTone::Requested => Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
        StatusTone::Waiting => Style::default().fg(Color::Yellow),
        StatusTone::Blocked => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        StatusTone::Terminal => Style::default().fg(Color::DarkGray),
    };

    let mut spans = vec![
        Span::styled(pointer, pointer_style),
        Span::styled(tree_prefix, apply_bg(Style::default().fg(Color::DarkGray))),
        Span::styled(
            branch_glyph,
            apply_bg(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ),
        Span::styled(id_part, id_style),
        Span::styled(rest_part, slug_style),
        Span::styled(count_suffix, apply_bg(Style::default().fg(Color::DarkGray))),
    ];
    if let Some((text, style)) = pr_suffix {
        spans.push(Span::styled(text, apply_bg(style)));
    }
    spans.extend([
        Span::styled(label_pad, apply_bg(Style::default())),
        Span::styled(" ", apply_bg(Style::default())),
    ]);

    if status_w < 2 {
        // Compact: a status light in the agent's phase color, else the tone's color.
        let light = match &status.active_actor {
            Some(actor) => Style::default().fg(GanttPhase::from_actor(actor).color()),
            None => status_style,
        };
        spans.push(Span::styled("●", apply_bg(light)));
    } else if let Some(actor) = &status.active_actor {
        let dot_color = GanttPhase::from_actor(actor).color();
        let text_w = status_w.saturating_sub(2);
        let role_text = format!("{:<text_w$}", truncate_ellipsis(&status.label, text_w));
        spans.push(Span::styled("● ", apply_bg(Style::default().fg(dot_color))));
        spans.push(Span::styled(role_text, apply_bg(status_style)));
    } else {
        let status_text = format!("{:<status_w$}", truncate_ellipsis(&status.label, status_w));
        spans.push(Span::styled(status_text, apply_bg(status_style)));
    }
    spans.push(Span::styled(" ", apply_bg(Style::default())));

    let bar_spans = render_gantt_bar_spans(app, row, bar_w, window_secs, offset_secs, now, row_bg);
    spans.extend(bar_spans);

    (Line::from(spans), toggle)
}

#[derive(Clone, Copy)]
struct GanttCell {
    ch: char,
    fg: Color,
    bg: Option<Color>,
}

/// Epoch-anchored integer column grid for the Gantt timeline.
///
/// Absolute column `k` covers the Unix-epoch millisecond interval
/// `[k·window/bar_w, (k+1)·window/bar_w)`, computed exactly in integers, so every row and every
/// frame shares one grid. NOW occupies the last visible cell (snapped *up* to its column end),
/// and the pan offset is rounded (half up) to whole columns. A completed endpoint's screen
/// column `abs_col(t) - left_col` therefore only changes when `now` crosses a column boundary,
/// and then by exactly one cell for every row at once: widths and gaps never jitter.
#[derive(Clone, Copy, Debug)]
struct GanttAxis {
    bar_w: i128,
    window_ms: i128,
    /// Absolute column drawn at screen column 0.
    left_col: i128,
    offset_cols: i128,
}

impl GanttAxis {
    fn new(now: DateTime<Utc>, window_secs: i64, offset_secs: i64, bar_w: usize) -> Self {
        let bar_w = bar_w as i128;
        let window_ms = i128::from(window_secs.max(1)) * 1000;
        let offset_ms = i128::from(offset_secs) * 1000;
        let offset_cols = (2 * offset_ms * bar_w + window_ms).div_euclid(2 * window_ms);
        let mut axis = Self {
            bar_w,
            window_ms,
            left_col: 0,
            offset_cols,
        };
        axis.left_col = axis.abs_col(now) + 1 - offset_cols - bar_w;
        axis
    }

    /// Absolute (epoch-anchored) column containing `dt`; floor semantics, also pre-epoch.
    fn abs_col(&self, dt: DateTime<Utc>) -> i128 {
        (i128::from(dt.timestamp_millis()) * self.bar_w).div_euclid(self.window_ms)
    }

    /// Raw, unclipped screen column of `dt`.
    fn col(&self, dt: DateTime<Utc>) -> i128 {
        self.abs_col(dt) - self.left_col
    }

    /// Exclusive screen column of NOW (`bar_w` when unpanned).
    fn live_end(&self) -> i128 {
        self.bar_w + self.offset_cols
    }
}

#[allow(clippy::too_many_arguments)]
fn render_gantt_bar_spans(
    app: &App,
    row: &BuildTreeRow<'_>,
    bar_w: usize,
    window_secs: i64,
    offset_secs: i64,
    now: DateTime<Utc>,
    row_bg: Option<Color>,
) -> Vec<Span<'static>> {
    if bar_w == 0 {
        return Vec::new();
    }

    let b = row.build;
    let w = bar_w as i128;
    let axis = GanttAxis::new(now, window_secs, offset_secs, bar_w);
    // Raw i128 screen columns are clipped only at paint time.
    let clip = |c: i128, hi: i128| c.clamp(0, hi) as usize;
    // An endpoint with no usable parsed time is live: anchored to NOW (`live_end`).
    let end_col = |end: Option<DateTime<Utc>>| end.map_or(axis.live_end(), |dt| axis.col(dt));

    // If the start can't be parsed it falls back to `now`, i.e. `col(now) = bar_w-1+offset_cols`.
    let build_start = earliest_build_time(app, b).unwrap_or(now);
    let build_end = if matches!(b.status.as_str(), "merged" | "aborted") {
        parse_rfc3339_utc(&b.updated_at)
    } else {
        None
    };

    let mut cells = gantt_grid_cells(bar_w, row_bg);

    // 1. Base span for the build's lifecycle (thin `─` track between phases), min 1 column
    let bs = axis.col(build_start);
    let be = end_col(build_end).max(bs + 1);
    let b_start_col = clip(bs, w);
    let b_end_col = clip(be, w);

    let base_color = if row.is_integration_branch {
        Color::Yellow
    } else {
        Color::Rgb(58, 63, 76)
    };
    for cell in cells.iter_mut().take(b_end_col).skip(b_start_col) {
        if row.is_integration_branch || cell.ch == ' ' {
            cell.ch = '─';
            cell.fg = base_color;
        }
    }

    // 2. Collect specialist phase segments from `turn_runs` (`lead:` turns are short
    //    coordination heartbeats that overlap specialists and shouldn't clutter or slice cards).
    let turns = app
        .build_turn_runs
        .get(&b.id)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut latest_specialist_end: Option<i128> = None;
    let mut has_any_specialist = false;
    let mut cards: Vec<(usize, usize, GanttPhase, bool)> = Vec::new();
    for turn in turns {
        let phase = GanttPhase::from_actor(&turn.actor);
        if phase == GanttPhase::Lead {
            continue;
        }
        has_any_specialist = true;
        let Some(t_start) = parse_rfc3339_utc(&turn.started_at) else {
            continue;
        };
        // Floor start, exclusive floor end (adjacent turns tile exactly), min width 1.
        let s = axis.col(t_start);
        let e = end_col(turn.ended_at.as_deref().and_then(parse_rfc3339_utc)).max(s + 1);
        latest_specialist_end = Some(latest_specialist_end.map_or(e, |prev| prev.max(e)));

        if e <= 0 || s >= w {
            continue;
        }
        cards.push((clip(s, w - 1), clip(e, w), phase, s < 0));
    }

    // 3. If a non-integration build has no specialist turns yet, show its stage card.
    //    Record its raw end so the idle tail (step 4) starts after it instead of over it.
    let mut fallback_card_end: Option<i128> = None;
    if !row.is_integration_branch && !has_any_specialist && b_end_col > b_start_col {
        let fallback_phase = match b.stage.as_str() {
            "planning" => Some(GanttPhase::Plan),
            "plan_review" | "code_review" | "review" => Some(GanttPhase::Review),
            "coding" => Some(GanttPhase::Code),
            "testing" => Some(GanttPhase::Test),
            _ => None,
        };
        if let Some(phase) = fallback_phase {
            cards.push((b_start_col, b_end_col, phase, bs < 0));
            fallback_card_end = Some(be);
        }
    }

    // Two-pass card rendering: pass 1 paints tinted card fills + `▎` start edges and records
    // cell ownership; pass 2 writes labels strictly within each card's unobstructed span so
    // overlapping turns can never slice through a label.
    let mut owner: Vec<Option<usize>> = vec![None; bar_w];
    for (card_idx, &(c0, c1, phase, clipped_left)) in cards.iter().enumerate() {
        if c1 <= c0 {
            continue;
        }
        let color = phase.color();
        let tint = phase.dark_tint();
        for col in c0..c1 {
            cells[col].ch = ' ';
            cells[col].fg = color;
            cells[col].bg = Some(tint);
            owner[col] = Some(card_idx);
        }
        if !clipped_left {
            cells[c0].ch = '▎';
            cells[c0].fg = color;
            cells[c0].bg = Some(tint);
        }
    }
    for (card_idx, &(c0, c1, phase, clipped_left)) in cards.iter().enumerate() {
        // Leave `▎` on normal cards or `◀ ` (2 cols) on left-clipped cards.
        let text_start = if clipped_left { c0 + 2 } else { c0 + 1 };
        if text_start >= c1 {
            continue;
        }
        let mut unobstructed_end = text_start;
        while unobstructed_end < c1 && owner[unobstructed_end] == Some(card_idx) {
            unobstructed_end += 1;
        }
        let text_budget = unobstructed_end
            .saturating_sub(text_start)
            .saturating_sub(1);
        if let Some(word) = phase.pick_label(text_budget) {
            let color = phase.color();
            for (i, ch) in word.chars().enumerate() {
                cells[text_start + i].ch = ch;
                cells[text_start + i].fg = color;
            }
        }
    }

    // 4. Tail styling after the last card (1-dash left-aligned dashed rails). A fallback
    //    stage card spans to the build end, so it suppresses the tail entirely.
    let tail_s = latest_specialist_end.or(fallback_card_end).unwrap_or(bs);
    if !row.is_integration_branch
        && app.active_turn_for_build(&b.id).is_none()
        && tail_s < be
        && be > 0
        && tail_s < w
    {
        let tail_start_col = clip(tail_s, w);
        if b_end_col > tail_start_col {
            let (dash, tail_color, full_word, short_word) = match b.status.as_str() {
                "blocked" => ('╍', Color::Red, Some("blocked"), Some("blk")),
                "ready_to_merge" => ('╌', Color::Yellow, Some("waiting"), Some("wait")),
                "active" if app.queued_build_ids.contains(&b.id) => {
                    ('╌', Color::Cyan, Some("queued"), Some("queue"))
                }
                "active" => ('╌', Color::DarkGray, None, None),
                _ => ('─', Color::DarkGray, None, None),
            };
            for cell in cells.iter_mut().take(b_end_col).skip(tail_start_col) {
                cell.ch = dash;
                cell.fg = tail_color;
                cell.bg = row_bg;
            }
            let len = b_end_col - tail_start_col;
            // 1 leading dash + ` word ` + >=1 trailing dash
            let word_budget = len.saturating_sub(4);
            let picked = full_word
                .filter(|w| word_budget >= w.len())
                .or_else(|| short_word.filter(|w| word_budget >= w.len()));
            if let Some(word) = picked {
                let padded = format!(" {word} ");
                let start = tail_start_col + 1;
                for (i, ch) in padded.chars().enumerate() {
                    if start + i < b_end_col {
                        cells[start + i].ch = ch;
                        cells[start + i].fg = tail_color;
                        cells[start + i].bg = row_bg;
                    }
                }
            }
        }
    }

    // 5. Child-landing diamonds (`◆`) on integration branches
    if row.is_integration_branch {
        for ts in &row.landed_timestamps {
            if let Some(dt) = parse_rfc3339_utc(ts)
                && let col = axis.col(dt)
                && (0..w).contains(&col)
            {
                let col = col as usize;
                cells[col].ch = '◆';
                cells[col].fg = Color::Green;
                cells[col].bg = row_bg;
            }
        }
    }

    // 6. Left/right overflow markers when a build extends beyond the visible window
    if bs < 0 && !cells.is_empty() {
        cells[0].ch = '◀';
        cells[0].fg = Color::DarkGray;
        cells[0].bg = row_bg;
    }
    if be > w && !cells.is_empty() {
        cells[bar_w - 1].ch = '▶';
        cells[bar_w - 1].fg = Color::DarkGray;
        cells[bar_w - 1].bg = row_bg;
    }

    gantt_cells_to_spans(cells)
}

/// Blank timeline cells with the faint `┆` time-axis guides.
fn gantt_grid_cells(bar_w: usize, row_bg: Option<Color>) -> Vec<GanttCell> {
    let grid_cols = if bar_w >= 36 {
        [Some(bar_w / 3), Some((bar_w * 2) / 3)]
    } else {
        [None, None]
    };
    let grid_fg = Color::Rgb(46, 50, 62);
    (0..bar_w)
        .map(|col| GanttCell {
            ch: if grid_cols.contains(&Some(col)) {
                '┆'
            } else {
                ' '
            },
            fg: grid_fg,
            bg: row_bg,
        })
        .collect()
}

/// Run-length compresses adjacent timeline cells of the same (fg, bg) into compact spans.
fn gantt_cells_to_spans(cells: Vec<GanttCell>) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut cur_text = String::new();
    let mut cur_key: Option<(Color, Option<Color>)> = None;
    let style_of = |fg: Color, bg: Option<Color>| {
        let st = Style::default().fg(fg);
        match bg {
            Some(bg) => st.bg(bg),
            None => st,
        }
    };
    for cell in cells {
        let key = (cell.fg, cell.bg);
        if cur_key != Some(key) {
            if let Some((fg, bg)) = cur_key {
                spans.push(Span::styled(
                    std::mem::take(&mut cur_text),
                    style_of(fg, bg),
                ));
            }
            cur_key = Some(key);
        }
        cur_text.push(cell.ch);
    }
    if let Some((fg, bg)) = cur_key {
        spans.push(Span::styled(cur_text, style_of(fg, bg)));
    }
    spans
}

/// One channel row of the Agents pane (ADR 029).
struct ChannelActivityRow<'a> {
    id: String,
    /// `#<id>`, or `@<peer>` for a chat.
    label: String,
    /// The channel's turns, chronological.
    turns: &'a [TurnRun],
    /// Actor of the newest running turn.
    running_actor: Option<String>,
    queued: bool,
}

/// The Agents pane's channel rows: repo channels, enabled custom channels, then visible chats,
/// each shown only while an agent runs or is queued in it, or while one of its turns overlaps
/// the displayed window `[now − offset − window, now − offset]` (a running turn ends at `now`).
fn channel_activity_rows(
    app: &App,
    window_secs: i64,
    offset_secs: i64,
    now: DateTime<Utc>,
) -> Vec<ChannelActivityRow<'_>> {
    let right = now - chrono::Duration::seconds(offset_secs);
    let left = right - chrono::Duration::seconds(window_secs);
    let mut chans: Vec<&TuiChannelSummary> = app
        .channels
        .iter()
        .filter(|c| c.kind == "repo" || c.kind == "custom")
        .collect();
    chans.extend(app.visible_dms());
    chans
        .into_iter()
        .filter_map(|c| {
            let turns = app
                .channel_turns
                .get(&c.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let running_actor = turns
                .iter()
                .rev()
                .find(|t| t.ended_at.is_none())
                .map(|t| t.actor.clone());
            let queued = app.queued_channels.contains(&c.id);
            let in_window = turns.iter().any(|t| {
                let Some(start) = parse_rfc3339_utc(&t.started_at) else {
                    return false;
                };
                let end = t
                    .ended_at
                    .as_deref()
                    .and_then(parse_rfc3339_utc)
                    .unwrap_or(now);
                start <= right && end >= left
            });
            (running_actor.is_some() || queued || in_window).then(|| ChannelActivityRow {
                id: c.id.clone(),
                label: match c.peer.as_deref() {
                    Some(peer) if c.kind == "dm" => format!("@{peer}"),
                    _ => format!("#{}", c.id),
                },
                turns,
                running_actor,
                queued,
            })
        })
        .collect()
}

/// Renders one channel row: label, STATUS (`● <actor>`, `QUEUED` or `idle`) and Lead-coloured
/// turn cards labelled by actor.
#[allow(clippy::too_many_arguments)]
fn build_channel_gantt_row(
    row: &ChannelActivityRow<'_>,
    slug_w: usize,
    status_w: usize,
    bar_w: usize,
    window_secs: i64,
    offset_secs: i64,
    now: DateTime<Utc>,
) -> Line<'static> {
    let label = truncate_display_width(&row.label, slug_w);
    let pad = " ".repeat(slug_w.saturating_sub(display_width(&label)));
    let mut spans = vec![
        Span::raw("  "),
        Span::styled(label, Style::default().fg(Color::White)),
        Span::raw(pad),
        Span::raw(" "),
    ];
    let lead = GanttPhase::Lead;
    let running_style = Style::default()
        .fg(Color::Green)
        .add_modifier(Modifier::BOLD);
    let queued_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let idle_style = Style::default().fg(Color::DarkGray);
    if status_w < 2 {
        // Compact: a status light in the Lead colour while running, else the tone's colour.
        let light = if row.running_actor.is_some() {
            Style::default().fg(lead.color())
        } else if row.queued {
            queued_style
        } else {
            idle_style
        };
        spans.push(Span::styled("●", light));
    } else if let Some(actor) = &row.running_actor {
        let text_w = status_w.saturating_sub(2);
        spans.push(Span::styled("● ", Style::default().fg(lead.color())));
        spans.push(Span::styled(
            format!("{:<text_w$}", truncate_ellipsis(actor, text_w)),
            running_style,
        ));
    } else {
        let (text, style) = if row.queued {
            ("QUEUED", queued_style)
        } else {
            ("idle", idle_style)
        };
        spans.push(Span::styled(
            format!("{:<status_w$}", truncate_ellipsis(text, status_w)),
            style,
        ));
    }
    spans.push(Span::raw(" "));

    if bar_w == 0 {
        return Line::from(spans);
    }
    let w = bar_w as i128;
    let axis = GanttAxis::new(now, window_secs, offset_secs, bar_w);
    let mut cells = gantt_grid_cells(bar_w, None);
    // (start col, end col, clipped left, actor)
    let mut cards: Vec<(usize, usize, bool, &str)> = Vec::new();
    for t in row.turns {
        let Some(t_start) = parse_rfc3339_utc(&t.started_at) else {
            continue;
        };
        let s = axis.col(t_start);
        let e = t
            .ended_at
            .as_deref()
            .and_then(parse_rfc3339_utc)
            .map_or(axis.live_end(), |dt| axis.col(dt))
            .max(s + 1);
        if e <= 0 || s >= w {
            continue;
        }
        cards.push((
            s.clamp(0, w - 1) as usize,
            e.clamp(0, w) as usize,
            s < 0,
            t.actor.as_str(),
        ));
    }
    let (color, tint) = (lead.color(), lead.dark_tint());
    let mut owner: Vec<Option<usize>> = vec![None; bar_w];
    for (idx, &(c0, c1, clipped, _)) in cards.iter().enumerate() {
        for col in c0..c1 {
            cells[col] = GanttCell {
                ch: ' ',
                fg: color,
                bg: Some(tint),
            };
            owner[col] = Some(idx);
        }
        if clipped {
            cells[c0].ch = '◀';
        } else {
            cells[c0].ch = '▎';
        }
    }
    // Labels stay within each card's unobstructed span (full actor, else three letters).
    for (idx, &(c0, c1, clipped, actor)) in cards.iter().enumerate() {
        let start = if clipped { c0 + 2 } else { c0 + 1 };
        let mut end = start;
        while end < c1 && owner[end] == Some(idx) {
            end += 1;
        }
        let budget = end.saturating_sub(start).saturating_sub(1);
        let word: String = if actor.chars().count() <= budget {
            actor.to_string()
        } else if budget >= 3 {
            actor.chars().take(3).collect()
        } else {
            continue;
        };
        for (i, ch) in word.chars().enumerate() {
            cells[start + i].ch = ch;
        }
    }
    spans.extend(gantt_cells_to_spans(cells));
    Line::from(spans)
}

fn render_director_section(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    let section_focused =
        !app.tabs_focused && !app.channels_open && app.focus == FocusPane::DirectorInput;

    let outer_border_style = pane_border_style(section_focused);
    let block = pane_block("#general".to_string(), section_focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 6 || inner.height < 2 {
        return;
    }

    let internal_div_style = Style::default().fg(Color::DarkGray);
    let bottom_y = area.y.saturating_add(area.height.saturating_sub(1));

    if area.width >= SIDE_BY_SIDE_MIN_WIDTH {
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(54),
                Constraint::Length(1),
                Constraint::Min(20),
            ])
            .split(inner);
        let feed_col = split[0];
        let div_col = split[1];
        let pinned_col = split[2];

        // Vertical divider between feed (left) and pinned message (right) with clean frame junctions.
        let div_x = div_col.x;
        put_border_cell(frame, div_x, area.y, "┬", outer_border_style);
        for y in div_col.y..div_col.y.saturating_add(div_col.height) {
            put_border_cell(frame, div_x, y, "│", internal_div_style);
        }
        put_border_cell(frame, div_x, bottom_y, "┴", outer_border_style);

        render_general_feed_column(
            frame,
            feed_col,
            app,
            hits,
            area.x,
            outer_border_style,
            div_x,
            internal_div_style,
        );
        let pinned_metrics = render_general_pinned_content(frame, pinned_col, app, hits, true);
        if pinned_metrics.lines_below > 0 {
            draw_bottom_border_items(
                frame,
                bottom_y,
                pinned_col.x,
                pinned_col.width,
                pinned_col.x,
                &[],
                None,
                pinned_metrics.lines_below,
            );
        }
    } else {
        let pinned_w = inner.width.saturating_sub(2) as usize;
        let pinned_rows = prewrap_rows(build_general_pinned_lines(app, true, pinned_w), pinned_w)
            .lines
            .len();
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(stacked_pinned_height(pinned_rows, inner.height, 38)),
                Constraint::Length(1),
                Constraint::Min(4),
            ])
            .split(inner);
        let pinned_area = split[0];
        let div_row = split[1];
        let feed_area = split[2];

        let right_border_x = area.x.saturating_add(area.width.saturating_sub(1));
        put_border_cell(frame, area.x, div_row.y, "├", outer_border_style);
        for x in div_row.x..div_row.x.saturating_add(div_row.width) {
            put_border_cell(frame, x, div_row.y, "─", internal_div_style);
        }
        put_border_cell(frame, right_border_x, div_row.y, "┤", outer_border_style);

        let pinned_metrics = render_general_pinned_content(frame, pinned_area, app, hits, true);
        if pinned_metrics.lines_below > 0 {
            draw_bottom_border_items(
                frame,
                div_row.y,
                div_row.x,
                div_row.width,
                div_row.x,
                &[],
                None,
                pinned_metrics.lines_below,
            );
        }
        render_general_feed_column(
            frame,
            feed_area,
            app,
            hits,
            area.x,
            outer_border_style,
            right_border_x,
            outer_border_style,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_general_feed_column(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    hits: &mut HitRegions,
    left_border_x: u16,
    left_junction_style: Style,
    right_border_x: u16,
    right_junction_style: Style,
) {
    let input_h = compute_director_input_height(app, area);
    let chat_split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(2), Constraint::Length(input_h)])
        .split(area);

    let metrics = render_general_messages_content(frame, chat_split[0], app, hits);
    render_inline_general_composer(
        frame,
        chat_split[1],
        app,
        hits,
        left_border_x,
        left_junction_style,
        right_border_x,
        right_junction_style,
        metrics.lines_below,
    );
}

fn render_general_pinned_content(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    hits: &mut HitRegions,
    show_inner_header: bool,
) -> ScrollRenderMetrics {
    hits.briefing_pane = Some(area);
    if area.width < 4 || area.height < 1 {
        return ScrollRenderMetrics::default();
    }
    let inner = Rect::new(
        area.x.saturating_add(1),
        area.y,
        area.width.saturating_sub(2),
        area.height,
    );
    if inner.width < 2 || inner.height < 1 {
        return ScrollRenderMetrics::default();
    }

    let mut lines = build_general_pinned_lines(app, show_inner_header, inner.width as usize);
    lines.set_block(BlockKey::Whole.id());
    let metrics = render_scrollable_linked(
        frame,
        inner,
        lines,
        app.briefing_scroll,
        false,
        Some(&LinkOwner::Dashboard),
        Some((SelectPane::DashboardPinned, area)),
        hits,
    );
    hits.briefing_max_scroll = metrics.max_scroll;
    metrics
}

fn build_general_pinned_lines(app: &App, show_inner_header: bool, width: usize) -> LinkedLines {
    let mut lines: Vec<Line<'static>> = Vec::new();
    if show_inner_header {
        let mut header_spans = vec![Span::styled(
            "Pinned",
            Style::default()
                .fg(Color::Gray)
                .add_modifier(Modifier::BOLD),
        )];
        if let Some(ts) = app.director_last_seen_at.as_deref() {
            header_spans.push(Span::styled(
                format!(" · {}", format_hhmm(ts, app.display_tz)),
                Style::default().fg(Color::DarkGray),
            ));
        }
        lines.push(Line::from(header_spans));
        lines.push(Line::from(""));
    } else if let Some(ts) = app.director_last_seen_at.as_deref() {
        lines.push(Line::from(Span::styled(
            format!("Updated {}", format_hhmm(ts, app.display_tz)),
            Style::default().fg(Color::DarkGray),
        )));
        lines.push(Line::from(""));
    }
    lines.extend(runner_override_lines(app));
    let mut linked = LinkedLines::from_lines(lines);
    linked.append(markdown::render_briefing_linked(
        app.director_briefing.as_deref().unwrap_or_default(),
        width,
        app.display_tz,
    ));
    linked
}

/// Compact per-build / per-spawn override summary for one build (`None` when it has none), shown
/// atop that build channel's Pinned pane.
fn build_overrides_summary(app: &App, slug: &str) -> Option<String> {
    let builds: Vec<_> = app
        .build_runner_overrides
        .iter()
        .filter(|o| o.build == slug)
        .cloned()
        .collect();
    let jobs: Vec<_> = app
        .spawn_runner_overrides
        .iter()
        .filter(|j| j.build == slug)
        .cloned()
        .collect();
    // Already scoped to this build's channel, so drop the build prefix (`coder→codex`).
    let prefix = format!("{slug}/");
    let items: Vec<String> = compact_build_override_items(&builds, &jobs, app.now())
        .into_iter()
        .map(|i| i.strip_prefix(&prefix).map(str::to_string).unwrap_or(i))
        .collect();
    (!items.is_empty()).then(|| items.join(" · "))
}

/// Compact runner-override / fallback-hold lines shown atop the Briefing (hidden when empty).
fn runner_override_lines(app: &App) -> Vec<Line<'static>> {
    let now = app.now();
    let mut lines = Vec::new();
    let mut items: Vec<String> = compact_overrides_summary(&app.runner_overrides, now)
        .into_iter()
        .collect();
    // Builds are labelled by ticket ID (as in the BUILD column), falling back to the slug.
    let label = |slug: &str| {
        app.builds
            .iter()
            .find(|b| b.slug == slug)
            .and_then(|b| b.ticket_id.clone())
            .unwrap_or_else(|| slug.to_string())
    };
    let builds: Vec<_> = app
        .build_runner_overrides
        .iter()
        .map(|o| crate::board::BuildRunnerOverride {
            build: label(&o.build),
            ..o.clone()
        })
        .collect();
    let jobs: Vec<_> = app
        .spawn_runner_overrides
        .iter()
        .map(|j| crate::runner_overrides::SpawnOverrideItem {
            build: label(&j.build),
            ..j.clone()
        })
        .collect();
    items.extend(compact_build_override_items(&builds, &jobs, now));
    if !items.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("overrides: ", Style::default().fg(Color::DarkGray)),
            Span::styled(items.join(" · "), Style::default().fg(Color::Yellow)),
        ]));
    }
    if let Some(hold) = &app.director_fallback_hold {
        lines.push(Line::from(Span::styled(
            format_hold_line(hold, now),
            Style::default().fg(Color::Red),
        )));
    }
    if !lines.is_empty() {
        lines.push(Line::from(""));
    }
    lines
}

/// Full calm pulse cycle for the `●` dot on the Director presence indicator.
const PULSE_PERIOD: Duration = Duration::from_millis(2850);

/// Sine-wave pulse intensity in `[0, 1]`: 1.0 (peak) at 0, 0.0 (trough) at half a period.
fn pulse_intensity(elapsed: Duration) -> f64 {
    let period = PULSE_PERIOD.as_secs_f64();
    let phase = elapsed.as_secs_f64().rem_euclid(period) / period;
    0.5 * (1.0 + (std::f64::consts::TAU * phase).cos())
}

/// Interpolates the truecolor pulse foreground between the palette's trough and peak along
/// the sine wave.
fn pulse_rgb(elapsed: Duration, palette: PulsePalette) -> Color {
    let t = pulse_intensity(elapsed);
    let PulsePalette { peak, trough } = palette;
    let lerp = |lo: u8, hi: u8| -> u8 {
        let v = f64::from(lo) + (f64::from(hi) - f64::from(lo)) * t;
        v.round().clamp(0.0, 255.0) as u8
    };
    Color::Rgb(
        lerp(trough.0, peak.0),
        lerp(trough.1, peak.1),
        lerp(trough.2, peak.2),
    )
}

/// Glyph + style for the pulsing `●` dot only: smooth sine-wave RGB pulse on truecolor
/// terminals (between the palette's endpoints), otherwise a slow `●`/`◉` toggle in
/// `Color::Cyan` that ignores the palette.
fn working_dot(elapsed: Duration, truecolor: bool, palette: PulsePalette) -> (&'static str, Style) {
    if truecolor {
        let style = Style::default()
            .fg(pulse_rgb(elapsed, palette))
            .remove_modifier(Modifier::BOLD);
        return ("●", style);
    }
    let half_ms = PULSE_PERIOD.as_millis() / 2;
    let glyph = if (elapsed.as_millis() / half_ms).is_multiple_of(2) {
        "●"
    } else {
        "◉"
    };
    (
        glyph,
        Style::default()
            .fg(Color::Cyan)
            .remove_modifier(Modifier::BOLD),
    )
}

/// Inline indicator appended beneath a channel's messages when its responder (`director`
/// or `lead`) is queued for or actively working on a reply to a message in that channel.
fn channel_reply_indicator(
    state: ChannelReplyState,
    label: &str,
    app: &App,
) -> Option<Line<'static>> {
    match state {
        ChannelReplyState::Idle => None,
        ChannelReplyState::Replying => {
            let (glyph, dot_style) =
                working_dot(app.anim_elapsed, app.truecolor, app.pulse_palette);
            Some(Line::from(vec![
                Span::styled(glyph, dot_style),
                Span::raw(" "),
                Span::styled(
                    label.to_string(),
                    Style::default()
                        .fg(Color::Cyan)
                        .remove_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    " is replying…",
                    Style::default()
                        .fg(Color::Gray)
                        .remove_modifier(Modifier::BOLD),
                ),
            ]))
        }
        ChannelReplyState::Queued => Some(Line::from(vec![
            Span::styled(
                "○",
                Style::default()
                    .fg(Color::Gray)
                    .remove_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" waiting for {label}…"),
                Style::default()
                    .fg(Color::Gray)
                    .remove_modifier(Modifier::BOLD),
            ),
        ])),
    }
}

fn render_general_messages_content(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    hits: &mut HitRegions,
) -> ScrollRenderMetrics {
    hits.director_chat_pane = Some(area);
    if area.width < 4 || area.height < 1 {
        return ScrollRenderMetrics::default();
    }
    let inner = Rect::new(
        area.x.saturating_add(1),
        area.y,
        area.width.saturating_sub(2),
        area.height,
    );
    if inner.width < 2 || inner.height < 1 {
        return ScrollRenderMetrics::default();
    }

    let mut lines = render_message_lines_inner(
        &app.director_messages,
        inner.width as usize,
        false,
        app.display_tz,
    );
    if let Some(reply_line) = channel_reply_indicator(app.general_reply_state, "director", app) {
        push_reply_indicator(&mut lines, reply_line, !app.director_messages.is_empty());
    }
    let metrics = render_scrollable_linked(
        frame,
        inner,
        lines,
        app.director_chat_scroll,
        app.director_chat_follow_bottom,
        Some(&LinkOwner::Dashboard),
        Some((SelectPane::DashboardChat, area)),
        hits,
    );
    hits.director_chat_max_scroll = metrics.max_scroll;
    metrics
}

/// Appends the animated reply indicator as never-copied decor rows, so its pulse never
/// invalidates a selection.
fn push_reply_indicator(lines: &mut LinkedLines, reply_line: Line<'static>, gap: bool) {
    let block = BlockKey::Static("reply").id();
    if gap {
        lines.push_line_meta(
            Line::from(""),
            RowMeta {
                block,
                ..RowMeta::decor()
            },
        );
    }
    lines.push_line_meta(
        reply_line,
        RowMeta {
            block,
            ..RowMeta::decor()
        },
    );
}

/// The centered `New chat` DM picker (ADR 025, `interface.md` §2 "Direct messages").
/// A `NEW AGENT` harness row leads to a second step that picks its model (ADR 027 §5).
fn render_dm_picker(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    let Some(picker) = &app.dm_picker else {
        return;
    };
    struct Row {
        group: Option<&'static str>,
        handle: String,
        detail: String,
        tag: &'static str,
        tag_color: Color,
    }
    let (title, prompt, query, selected, rows, empty, hints): (
        String,
        &str,
        &str,
        usize,
        Vec<Row>,
        &str,
        [&str; 3],
    ) = match &picker.model_step {
        Some(step) => (
            format!(" New chat · {} ", step.label),
            " Model: ",
            step.query.as_str(),
            step.selected,
            app.model_options()
                .into_iter()
                .map(|o| Row {
                    group: Some("MODEL"),
                    handle: o.model.unwrap_or_else(|| "default".into()),
                    detail: o.detail,
                    tag: "",
                    tag_color: Color::DarkGray,
                })
                .collect(),
            "  Type a model name.",
            ["↑/↓ select", "enter start", "esc back"],
        ),
        None => (
            " New chat ".to_string(),
            " To: @",
            picker.query.as_str(),
            picker.selected,
            app.filtered_dm_candidates()
                .into_iter()
                .map(|c| {
                    let (tag, tag_color) = if c.running {
                        ("● live ", Color::Green)
                    } else if c.existing {
                        ("open ", Color::DarkGray)
                    } else if c.harness.is_some() {
                        ("model › ", Color::DarkGray)
                    } else {
                        ("", Color::DarkGray)
                    };
                    Row {
                        group: Some(c.group.label()),
                        handle: match &c.harness {
                            Some((_, label)) => format!("+ {label}"),
                            None => format!("@{}", c.peer),
                        },
                        detail: c.detail,
                        tag,
                        tag_color,
                    }
                })
                .collect(),
            "  No agent matches.",
            ["↑/↓ select", "enter open", "esc cancel"],
        ),
    };

    let w = area.width.saturating_sub(4).min(64);
    let list_rows = {
        let mut groups = 0;
        let mut last = None;
        for r in &rows {
            if last != Some(r.group) {
                groups += 1;
                last = Some(r.group);
            }
        }
        rows.len().max(1) + groups * 2
    };
    let h = ((list_rows as u16) + 6)
        .max(9)
        .min(area.height.saturating_sub(2));
    if w < 24 || h < 7 {
        return;
    }
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height.saturating_sub(h)) / 3,
        w,
        h,
    );
    hits.dm_picker.area = Some(rect);
    frame.render_widget(ratatui::widgets::Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(
            title,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let iw = inner.width as usize;

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            prompt.trim_end_matches('@').to_string(),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            if prompt.ends_with('@') { "@" } else { "" },
            Style::default().fg(Color::Cyan),
        ),
        Span::styled(query.to_string(), Style::default().fg(Color::White)),
        Span::styled("█", Style::default().fg(Color::Cyan)),
    ]));
    lines.push(Line::from(Span::styled(
        "─".repeat(iw),
        Style::default().fg(Color::Rgb(45, 50, 60)),
    )));

    let mut row_lines: Vec<(usize, usize)> = Vec::new();
    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            empty,
            Style::default().fg(Color::DarkGray),
        )));
    }
    let mut last_group = None;
    let handle_w = rows
        .iter()
        .map(|r| r.handle.chars().count())
        .max()
        .unwrap_or(8)
        .min(iw / 2)
        .max(8);
    for (idx, r) in rows.iter().enumerate() {
        if last_group != Some(r.group) {
            if last_group.is_some() {
                lines.push(Line::from(""));
            }
            if let Some(g) = r.group {
                lines.push(Line::from(Span::styled(
                    format!(" {g}"),
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            last_group = Some(r.group);
        }
        let sel = idx == selected;
        let bg = sel.then_some(Color::Rgb(35, 45, 60));
        let with_bg = |mut s: Style| {
            if let Some(c) = bg {
                s = s.bg(c);
            }
            s
        };
        let handle = truncate_ellipsis(&r.handle, handle_w);
        let handle_pad = handle_w.saturating_sub(handle.chars().count()) + 2;
        let detail_budget = iw.saturating_sub(3 + handle_w + 2 + r.tag.chars().count() + 1);
        let detail = truncate_ellipsis(&r.detail, detail_budget.max(1));
        let pad =
            iw.saturating_sub(3 + handle_w + 2 + detail.chars().count() + r.tag.chars().count());
        row_lines.push((lines.len(), idx));
        lines.push(Line::from(vec![
            Span::styled(
                if sel { " ▸ " } else { "   " },
                with_bg(Style::default().fg(Color::Cyan)),
            ),
            Span::styled(
                handle,
                with_bg(if sel {
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Gray)
                }),
            ),
            Span::styled(" ".repeat(handle_pad), with_bg(Style::default())),
            Span::styled(detail, with_bg(Style::default().fg(Color::DarkGray))),
            Span::styled(" ".repeat(pad), with_bg(Style::default())),
            Span::styled(r.tag, with_bg(Style::default().fg(r.tag_color))),
        ]));
    }

    let visible_h = inner.height as usize;
    let sel_line = row_lines
        .iter()
        .find(|(_, i)| *i == selected)
        .map(|(l, _)| *l)
        .unwrap_or(0);
    let scroll = (sel_line + 1).saturating_sub(visible_h);
    for (line, idx) in &row_lines {
        if *line >= scroll && *line < scroll + visible_h {
            hits.dm_picker.rows.push((
                Rect::new(inner.x, inner.y + (*line - scroll) as u16, inner.width, 1),
                *idx,
            ));
        }
    }
    frame.render_widget(Paragraph::new(lines).scroll((scroll as u16, 0)), inner);
    draw_bottom_border_items(
        frame,
        rect.bottom() - 1,
        rect.x.saturating_add(1),
        rect.width.saturating_sub(2),
        rect.x.saturating_add(1),
        &hints,
        None,
        0,
    );
}

#[cfg(test)]
fn render_message_lines(messages: &[Message], width: usize) -> Vec<Line<'static>> {
    render_message_lines_inner(messages, width, true, Tz::UTC).lines
}

fn render_message_lines_inner(
    messages: &[Message],
    width: usize,
    show_threads: bool,
    tz: Tz,
) -> LinkedLines {
    if messages.is_empty() {
        let mut out = LinkedLines::from_lines(vec![Line::from(Span::styled(
            "(no messages)",
            Style::default().fg(Color::DarkGray),
        ))]);
        out.set_block(BlockKey::Static("empty").id());
        return out;
    }

    let mut lines = LinkedLines::default();
    for (idx, m) in messages.iter().enumerate() {
        if idx > 0 {
            lines.push_line_meta(
                Line::from(""),
                RowMeta {
                    block: BlockKey::Gap(m.id).id(),
                    ..RowMeta::default()
                },
            );
        }
        let block = BlockKey::Msg(m.id).id();
        let ts = format_hhmm(&m.created_at, tz);
        let is_reply = show_threads && m.thread_id.is_some();
        let prefix = if is_reply { "  ↳ " } else { "" };

        let mut header_spans = vec![Span::styled(
            format!("{prefix}{ts} "),
            Style::default().fg(Color::DarkGray),
        )];
        header_spans.extend(author_header_spans(&m.author));
        if show_threads && let Some(tid) = m.thread_id {
            header_spans.push(Span::styled(
                format!(" re #{tid}"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        let chips: Vec<HeaderChip> = m
            .attachments
            .iter()
            .map(|att| {
                let label = if att.kind == "image" {
                    // Show the persisted file name (`[image:img_….png]`), not the directory
                    // prefix.
                    let name = att.reference.rsplit('/').next().unwrap_or(&att.reference);
                    truncate_ellipsis(name, 28)
                } else {
                    truncate_ellipsis(&att.reference, 18)
                };
                // `[ticket:…]` chips link to the full (not ellipsized) reference.
                let target = (att.kind == "ticket")
                    .then(|| sanitize_log_line(&att.reference).trim().to_string())
                    .filter(|id| !id.is_empty());
                HeaderChip {
                    kind: att.kind.clone(),
                    label,
                    target,
                }
            })
            .collect();

        let body_indent = if is_reply { "      " } else { "  " };
        lines.append_block(
            layout_header_lines(header_spans, &chips, width, body_indent.len()),
            block,
        );
        lines.append_block(
            markdown::render_markdown_linked(
                &m.body,
                body_indent,
                width,
                MarkdownOptions {
                    base_style: Style::default(),
                    allowed_mentions: Some(&m.mentions),
                    display_tz: tz,
                },
            ),
            block,
        );
    }
    lines
}

/// A `[kind:label]` message header chip; `target` is the ticket id of a clickable
/// `[ticket:…]` chip.
struct HeaderChip {
    kind: String,
    label: String,
    target: Option<String>,
}

/// Lays out a message header so the wrapping Paragraph never has to: the lead spans first
/// (ellipsized if wider than `width`), then `[kind:label]` chips packed greedily by display
/// width. A chip that does not fit starts a new line indented by `indent` (aligned with the
/// body). Chips are never split; an over-wide chip has its label shortened. Every line is at
/// most `width` cells; `width == 0` emits nothing.
fn layout_header_lines(
    lead: Vec<Span<'static>>,
    chips: &[HeaderChip],
    width: usize,
    indent: usize,
) -> LinkedLines {
    let mut out = LinkedLines::default();
    if width == 0 {
        return out;
    }
    let indent = indent.min(width.saturating_sub(1));
    // The first row starts the header; chip continuation rows rejoin it through one space.
    let mut cur_meta = RowMeta::default();
    let mut cur = truncate_spans(lead, width);
    let mut cur_w: usize = cur.iter().map(|s| s.width()).sum();
    for chip in chips {
        let chip_style = if chip.target.is_some() {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::UNDERLINED)
        } else {
            Style::default().fg(Color::Cyan)
        };
        let text = format!("[{}:{}]", chip.kind, chip.label);
        let text_w = display_width(&text);
        let (col, text, text_w) = if cur_w + 1 + text_w <= width {
            cur.push(Span::raw(" "));
            (cur_w + 1, text, text_w)
        } else {
            out.push_line_meta(Line::from(std::mem::take(&mut cur)), cur_meta);
            cur_meta = RowMeta::soft(indent as u16, " ");
            let text = fit_chip(&chip.kind, &chip.label, width.saturating_sub(indent));
            let text_w = display_width(&text);
            cur.push(Span::raw(" ".repeat(indent)));
            (indent, text, text_w)
        };
        cur.push(Span::styled(text, chip_style));
        cur_w = col + text_w;
        if let Some(target) = &chip.target {
            out.links.push(LinkSeg {
                line: out.lines.len(),
                col,
                width: text_w,
                link: out.targets.len(),
            });
            out.targets.push(target.clone());
        }
    }
    out.push_line_meta(Line::from(cur), cur_meta);
    out
}

/// `[kind:label]` within `avail` cells: the label is shortened first; if even `[kind:…]` does
/// not fit, the whole chip text is truncated.
fn fit_chip(kind: &str, label: &str, avail: usize) -> String {
    let chip = format!("[{kind}:{label}]");
    if display_width(&chip) <= avail {
        return chip;
    }
    let frame_w = display_width(kind) + 3;
    if avail > frame_w {
        format!(
            "[{kind}:{}]",
            truncate_display_width(label, avail - frame_w)
        )
    } else {
        truncate_display_width(&chip, avail)
    }
}

/// Keeps `spans` within `width` cells; when they overflow, the span crossing the limit is
/// shortened (keeping its style) and ends in `…`, and later spans are dropped.
fn truncate_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let total: usize = spans.iter().map(|s| s.width()).sum();
    if total <= width {
        return spans;
    }
    let limit = width.saturating_sub(1);
    let mut out = Vec::new();
    let mut used = 0usize;
    let mut buf = [0u8; 4];
    for span in spans {
        let w = span.width();
        if used + w <= limit {
            used += w;
            out.push(span);
            continue;
        }
        let mut text = String::new();
        for ch in span.content.chars() {
            let ch_w = display_width(ch.encode_utf8(&mut buf));
            if used + ch_w > limit {
                break;
            }
            text.push(ch);
            used += ch_w;
        }
        if width > 0 {
            text.push('…');
        }
        out.push(Span::styled(text, span.style));
        break;
    }
    out
}

fn render_tickets_screen(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    if area.width < 20 || area.height < 4 {
        return;
    }

    let sidebar_w = ((area.width as u32 * 30) / 100).clamp(26, 42) as u16;
    let sidebar_w = sidebar_w.min(area.width.saturating_sub(20).max(16));

    let split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(sidebar_w), Constraint::Min(14)])
        .split(area);

    render_tickets_sidebar(frame, split[0], app, hits);
    render_ticket_detail(frame, split[1], app, hits);
}

fn render_tickets_sidebar(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    hits.tickets_sidebar = Some(area);
    let focused = !app.tabs_focused && app.tickets_focus == TicketsFocus::List;
    let block = pane_block("Tickets".to_string(), focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 6 || inner.height < 2 {
        return;
    }

    let (active, queue, triage) = app.grouped_tickets();
    let inner_w = inner.width as usize;
    let mut lines: Vec<Line> = Vec::new();
    let mut row_items: Vec<(usize, String)> = Vec::new();
    let mut selected_row: Option<usize> = None;

    let sections: [(&str, Vec<&Ticket>); 3] =
        [("ACTIVE", active), ("QUEUE", queue), ("TRIAGE", triage)];

    for (sec_idx, (heading, tickets)) in sections.iter().enumerate() {
        if sec_idx > 0 {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(Span::styled(
            format!(" {heading}"),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )));

        if tickets.is_empty() {
            lines.push(Line::from(Span::styled(
                "  (none)",
                Style::default().fg(Color::DarkGray),
            )));
            continue;
        }

        for ticket in tickets {
            let is_selected = app.selected_ticket_id.as_deref() == Some(ticket.id.as_str());
            let is_hovered = app.hovered_ticket_id.as_deref() == Some(ticket.id.as_str());
            if is_selected {
                selected_row = Some(lines.len());
            }
            row_items.push((lines.len(), ticket.id.clone()));

            let bg = if is_selected && focused {
                Some(Color::Rgb(35, 45, 60))
            } else if is_selected {
                Some(Color::Rgb(28, 32, 40))
            } else if is_hovered {
                Some(Color::Rgb(22, 27, 35))
            } else {
                None
            };
            let with_bg = |mut s: Style| {
                if let Some(c) = bg {
                    s = s.bg(c);
                }
                s
            };

            let caret = if is_selected { "▸ " } else { "  " };
            let caret_style = with_bg(if is_selected {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            });

            let id_prefix = format!("{} ", ticket.id);
            let id_w = display_width(&id_prefix);
            let title_budget = inner_w.saturating_sub(2 + id_w).max(2);
            let title_text = truncate_display_width(&ticket.title, title_budget);
            let used_w = 2 + id_w + display_width(&title_text);
            let pad_len = inner_w.saturating_sub(used_w);

            let id_style = with_bg(if is_selected {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            });
            let title_style = with_bg(if is_selected {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            });

            lines.push(Line::from(vec![
                Span::styled(caret, caret_style),
                Span::styled(id_prefix, id_style),
                Span::styled(title_text, title_style),
                Span::styled(" ".repeat(pad_len), with_bg(Style::default())),
            ]));
        }
    }

    let visible_h = inner.height as usize;
    let scroll_y = match selected_row {
        Some(row) if row >= visible_h => (row + 1 - visible_h) as u16,
        _ => 0,
    };

    for (line_idx, id) in row_items {
        let scroll = scroll_y as usize;
        if line_idx >= scroll && line_idx < scroll + visible_h {
            let screen_y = inner.y + (line_idx - scroll) as u16;
            hits.ticket_rows.push((screen_y, id));
        }
    }

    let lines_below = lines
        .len()
        .saturating_sub((scroll_y as usize).saturating_add(visible_h));
    frame.render_widget(Paragraph::new(lines).scroll((scroll_y, 0)), inner);
    if area.height >= 2 && area.width >= 4 {
        let hints: &[&str] = if focused { &["↑/↓ select"] } else { &[] };
        draw_bottom_border_items(
            frame,
            area.bottom() - 1,
            area.x.saturating_add(1),
            area.width.saturating_sub(2),
            area.x.saturating_add(1),
            hints,
            None,
            lines_below,
        );
    }
}

fn render_ticket_detail(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    hits.tickets_detail = Some(area);
    let focused = !app.tabs_focused && app.tickets_focus == TicketsFocus::Detail;

    let Some(ticket) = app.selected_ticket() else {
        let block = pane_block("Ticket".to_string(), focused).padding(Padding::new(1, 1, 1, 0));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width >= 4 && inner.height >= 1 {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "(no open tickets)",
                    Style::default().fg(Color::DarkGray),
                ))),
                inner,
            );
        }
        hits.tickets_detail_max_scroll = 0;
        return;
    };

    let title_budget = (area.width as usize).saturating_sub(4).max(8);
    let raw_title = format!("{} {}", ticket.id, ticket.title);
    let title = truncate_display_width(&raw_title, title_budget);
    let outer_border_style = pane_border_style(focused);
    let block = pane_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 4 || inner.height < 1 {
        return;
    }

    // Build compact 1-2 line metadata strip + joined horizontal divider rule.
    let mut meta_lines: Vec<Line<'static>> = Vec::new();
    let status_color = match ticket.status.as_str() {
        "in_progress" => Color::Green,
        "ready" => Color::Cyan,
        "triage" => Color::Yellow,
        _ => Color::DarkGray,
    };
    let priority_color = match ticket.priority.as_str() {
        "urgent" => Color::Red,
        "high" => Color::Yellow,
        "normal" => Color::Gray,
        _ => Color::DarkGray,
    };
    let mut line1: Vec<Span<'static>> = vec![
        Span::styled(
            ticket.status.clone(),
            Style::default()
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" · ", Style::default().fg(Color::DarkGray)),
        Span::styled(ticket.priority.clone(), Style::default().fg(priority_color)),
        Span::styled(" · target: ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            ticket.target_branch.clone(),
            Style::default().fg(Color::White),
        ),
    ];
    if let Some(build) = app.active_build_for_ticket(&ticket.id) {
        let binfo = app.build_status_info(build, app.is_integration_branch(build));
        let stage_color = match binfo.tone {
            StatusTone::Held => Color::Green,
            StatusTone::Requested => Color::Cyan,
            StatusTone::Waiting => Color::Yellow,
            StatusTone::Blocked => Color::Red,
            StatusTone::Terminal => Color::DarkGray,
        };
        line1.push(Span::styled(
            " · build: ",
            Style::default().fg(Color::DarkGray),
        ));
        line1.push(Span::styled(
            format!("{} ({})", build.stage, binfo.label),
            Style::default().fg(stage_color),
        ));
    }
    if ticket.kind == "node" {
        line1.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        line1.push(Span::styled("◈ node", Style::default().fg(Color::Cyan)));
    }
    let meta_budget = inner.width.saturating_sub(2) as usize;
    let mut line1 = LinkedSpanLine::from_spans(line1);
    if let Some(parent) = ticket.parent_id.as_deref() {
        line1.push(Span::styled(
            " · parent: ",
            Style::default().fg(Color::DarkGray),
        ));
        line1.push_link(
            Span::styled(
                parent.to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::UNDERLINED),
            ),
            LinkTarget::Ticket(parent.to_string()),
        );
    }
    let mut meta_links: Vec<Vec<(usize, usize, LinkTarget)>> = Vec::new();
    let (line, links) = line1.finish(meta_budget);
    meta_lines.push(line);
    meta_links.push(links);

    let mut line2 = LinkedSpanLine::default();
    let push_sep = |line: &mut LinkedSpanLine| {
        if !line.spans.is_empty() {
            line.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        }
    };
    if let Some(ch_id) = app.channel_for_ticket(&ticket.id) {
        line2.push(Span::styled(
            "channel: ",
            Style::default().fg(Color::DarkGray),
        ));
        line2.push_link(
            Span::styled(
                format!("#{ch_id}"),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::UNDERLINED),
            ),
            LinkTarget::Channel(ch_id),
        );
    }
    if !ticket.labels.is_empty() {
        push_sep(&mut line2);
        line2.push(Span::styled(
            "labels: ",
            Style::default().fg(Color::DarkGray),
        ));
        line2.push(Span::styled(
            ticket.labels.join(", "),
            Style::default().fg(Color::Cyan),
        ));
    }
    if !ticket.assignees.is_empty() {
        push_sep(&mut line2);
        line2.push(Span::styled(
            "assignees: ",
            Style::default().fg(Color::DarkGray),
        ));
        line2.push(Span::styled(
            ticket.assignees.join(", "),
            Style::default().fg(Color::White),
        ));
    }
    if !ticket.blocked_by.is_empty() {
        push_sep(&mut line2);
        let blocker_color = if ticket.blockers_resolved {
            Color::DarkGray
        } else {
            Color::Red
        };
        line2.push(Span::styled(
            "blocked by: ",
            Style::default().fg(Color::DarkGray),
        ));
        for (i, blocker) in ticket.blocked_by.iter().enumerate() {
            if i > 0 {
                line2.push(Span::styled(", ", Style::default().fg(blocker_color)));
            }
            line2.push_link(
                Span::styled(
                    blocker.clone(),
                    Style::default()
                        .fg(blocker_color)
                        .add_modifier(Modifier::UNDERLINED),
                ),
                LinkTarget::Ticket(blocker.clone()),
            );
        }
    }
    if let Some(url) = ticket.external_url.as_deref() {
        push_sep(&mut line2);
        line2.push(Span::styled(
            url.to_string(),
            Style::default().fg(Color::DarkGray),
        ));
    }
    if !line2.spans.is_empty() {
        let (line, links) = line2.finish(meta_budget);
        meta_lines.push(line);
        meta_links.push(links);
    }
    let owner = LinkOwner::Ticket(ticket.id.clone());

    let meta_rows = meta_lines.len() as u16;
    let body_area = if inner.height >= meta_rows + 3 {
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(meta_rows),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .split(inner);
        let meta_padded = Rect::new(
            split[0].x.saturating_add(1),
            split[0].y,
            split[0].width.saturating_sub(2),
            split[0].height,
        );
        frame.render_widget(Paragraph::new(meta_lines.clone()), meta_padded);
        let mut meta_rows = LinkedLines::from_lines(meta_lines);
        meta_rows.set_block(BlockKey::Whole.id());
        number_blocks(&mut meta_rows.meta);
        hits.selectables.push(SelectableHit {
            pane: SelectPane::TicketMeta(ticket.id.clone()),
            pane_rect: split[0],
            text_rect: meta_padded,
            scroll_top: 0,
            max_scroll: 0,
            rows: meta_rows.lines,
            meta: meta_rows.meta,
        });
        for (row, links) in meta_links.into_iter().enumerate() {
            let y = meta_padded.y.saturating_add(row as u16);
            for (col, width, target) in links {
                let x = meta_padded.x.saturating_add(col as u16);
                let width = (width as u16).min(meta_padded.right().saturating_sub(x));
                if width == 0 || y >= meta_padded.bottom() {
                    continue;
                }
                let group = hits.next_link_group;
                hits.next_link_group += 1;
                hits.ticket_links.push(TicketLinkHit {
                    rect: Rect::new(x, y, width, 1),
                    target,
                    owner: owner.clone(),
                    group,
                });
            }
        }

        let div_y = split[1].y;
        let right_border_x = area.x.saturating_add(area.width.saturating_sub(1));
        put_border_cell(frame, area.x, div_y, "├", outer_border_style);
        for x in split[1].x..split[1].x.saturating_add(split[1].width) {
            put_border_cell(frame, x, div_y, "─", Style::default().fg(Color::DarkGray));
        }
        put_border_cell(frame, right_border_x, div_y, "┤", outer_border_style);
        split[2]
    } else {
        inner
    };

    let body_padded = Rect::new(
        body_area.x.saturating_add(1),
        body_area.y.saturating_add(u16::from(body_area.height >= 4)),
        body_area.width.saturating_sub(2),
        body_area
            .height
            .saturating_sub(u16::from(body_area.height >= 4)),
    );
    if body_padded.width < 2 || body_padded.height < 1 {
        return;
    }

    let body_text = ticket.body.trim();
    let mut lines = if body_text.is_empty() {
        LinkedLines::from_lines(vec![Line::from(Span::styled(
            "(no description)",
            Style::default().fg(Color::DarkGray),
        ))])
    } else {
        markdown::render_markdown_linked(
            body_text,
            "",
            body_padded.width as usize,
            MarkdownOptions {
                base_style: Style::default().fg(Color::White),
                allowed_mentions: None,
                display_tz: app.display_tz,
            },
        )
    };

    lines.set_block(BlockKey::Whole.id());
    let metrics = render_scrollable_linked(
        frame,
        body_padded,
        lines,
        app.ticket_detail_scroll,
        false,
        Some(&owner),
        Some((SelectPane::TicketBody(ticket.id.clone()), body_area)),
        hits,
    );
    hits.tickets_detail_max_scroll = metrics.max_scroll;
    if area.height >= 2 && area.width >= 4 {
        let hints: &[&str] = if focused && metrics.max_scroll > 0 {
            &["↑/↓ scroll"]
        } else {
            &[]
        };
        draw_bottom_border_items(
            frame,
            area.bottom() - 1,
            area.x.saturating_add(1),
            area.width.saturating_sub(2),
            area.x.saturating_add(1),
            hints,
            None,
            metrics.lines_below,
        );
    }
}

/// One unwrapped metadata line whose spans may include internal links at known columns.
#[derive(Default)]
struct LinkedSpanLine {
    spans: Vec<Span<'static>>,
    width: usize,
    /// `(col, width, target)` of each linked span.
    links: Vec<(usize, usize, LinkTarget)>,
}

impl LinkedSpanLine {
    fn from_spans(spans: Vec<Span<'static>>) -> Self {
        let mut line = Self::default();
        for span in spans {
            line.push(span);
        }
        line
    }

    fn push(&mut self, span: Span<'static>) {
        self.width += span.width();
        self.spans.push(span);
    }

    fn push_link(&mut self, span: Span<'static>, target: LinkTarget) {
        let empty = match &target {
            LinkTarget::Ticket(s) | LinkTarget::Channel(s) => s.trim().is_empty(),
        };
        if !empty {
            self.links.push((self.width, span.width(), target));
        }
        self.push(span);
    }

    /// Truncates the line to `budget` cells like [`truncate_spans`] and keeps only the
    /// visible part of each link (never the `…` cell).
    fn finish(self, budget: usize) -> (Line<'static>, Vec<(usize, usize, LinkTarget)>) {
        let truncated = self.width > budget;
        let spans = truncate_spans(self.spans, budget);
        let shown: usize = spans.iter().map(Span::width).sum();
        let visible = if truncated {
            shown.saturating_sub(1)
        } else {
            shown
        };
        let links = self
            .links
            .into_iter()
            .filter(|(col, _, _)| *col < visible)
            .map(|(col, width, target)| (col, width.min(visible - col), target))
            .filter(|(_, width, _)| *width > 0)
            .collect();
        (Line::from(spans), links)
    }
}

fn render_channels_screen(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    if area.width < 20 || area.height < 4 {
        return;
    }

    // Too narrow for the list beside a readable channel: show one pane at a time, the list
    // while it has focus and the selected channel otherwise (Tab, ←/→ and Enter switch).
    if area.width < CHANNELS_SPLIT_MIN_WIDTH {
        if !app.tabs_focused && app.channels_focus == ChannelsFocus::List {
            render_channels_sidebar(frame, area, app, hits);
        } else {
            render_feed_view(frame, area, app, hits);
        }
        return;
    }

    let sidebar_w = ((area.width as u32 * 26) / 100).clamp(24, 36) as u16;
    let sidebar_w = sidebar_w.min(area.width.saturating_sub(20).max(16));

    let split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(sidebar_w), Constraint::Min(14)])
        .split(area);

    render_channels_sidebar(frame, split[0], app, hits);
    render_feed_view(frame, split[1], app, hits);
}

/// `@actor`, prefixed with `↻ ` when the turn resumed an interrupted turn's native session.
fn agent_display_name(turn: &TurnRun) -> String {
    if turn.resumed_from_turn_id.is_some() {
        format!("↻ @{}", turn.actor)
    } else {
        format!("@{}", turn.actor)
    }
}

/// Right-hand tag of an agent row: elapsed time while running, `held` for a held
/// turn, otherwise the turn outcome (`succeeded`, `interrupted/shutdown`, ...).
fn agent_right_tag(turn: &TurnRun, running: bool, now: DateTime<Utc>) -> String {
    if turn.reconcile_hold.is_some() && turn.ended_at.is_none() {
        " held".to_string()
    } else if running {
        format!(" {}", format_elapsed(&turn.started_at, now))
    } else if turn.ended_at.is_some() && turn.outcome.is_some() {
        format!(" {}", turn.outcome_label())
    } else {
        " done".to_string()
    }
}

fn render_channels_sidebar(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    hits.modal_sidebar = Some(area);
    let focused = !app.tabs_focused && app.channels_focus == ChannelsFocus::List;
    let channels = app.visible_channels();
    let agents = app.visible_agents();
    let title = "Channels".to_string();
    let block = pane_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 6 || inner.height < 2 {
        return;
    }

    let inner_w = inner.width as usize;
    let mut lines: Vec<Line> = Vec::new();
    let mut row_items: Vec<(usize, FeedItem)> = Vec::new();
    let mut selected_row: Option<usize> = None;

    // CHANNELS section (clean passive list — no unread counts or `!` indicators)
    lines.push(Line::from(Span::styled(
        " CHANNELS",
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    )));

    for ch in &channels {
        let item = FeedItem::Channel(ch.id.clone());
        let is_selected =
            matches!(&app.selected_feed, FeedLoadTarget::Channel(sel) if *sel == ch.id);
        let is_hovered = app.hovered_feed_item.as_ref() == Some(&item);
        if is_selected {
            selected_row = Some(lines.len());
        }
        row_items.push((lines.len(), item));

        let name_budget = inner_w.saturating_sub(2).max(4);
        let raw_name = format!("#{}", ch.id);
        let display_name = truncate_ellipsis(&raw_name, name_budget);
        let pad_len = inner_w.saturating_sub(2 + display_name.chars().count());

        let bg = if is_selected && focused {
            Some(Color::Rgb(35, 45, 60))
        } else if is_selected {
            Some(Color::Rgb(28, 32, 40))
        } else if is_hovered {
            Some(Color::Rgb(22, 27, 35))
        } else {
            None
        };
        let with_bg = |mut s: Style| {
            if let Some(c) = bg {
                s = s.bg(c);
            }
            s
        };

        let pointer = if is_selected { "▸ " } else { "  " };
        let name_style = if is_selected {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };

        lines.push(Line::from(vec![
            Span::styled(
                pointer,
                with_bg(Style::default().fg(if is_selected && focused {
                    Color::Cyan
                } else {
                    Color::DarkGray
                })),
            ),
            Span::styled(display_name, with_bg(name_style)),
            Span::styled(" ".repeat(pad_len), with_bg(Style::default())),
        ]));
    }

    // CHATS section (ADR 025): one `@<peer>` row per visible DM, then `+ New`.
    let mut dm_close_lines: Vec<(usize, String)> = Vec::new();
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " CHATS",
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    )));
    for ch in app.visible_dms() {
        let item = FeedItem::Channel(ch.id.clone());
        let is_selected =
            matches!(&app.selected_feed, FeedLoadTarget::Channel(sel) if *sel == ch.id);
        let is_hovered = app.hovered_feed_item.as_ref() == Some(&item);
        if is_selected {
            selected_row = Some(lines.len());
        }
        row_items.push((lines.len(), item));
        let peer = ch.peer.as_deref().unwrap_or_default();
        let running = app.active_turn_runs.iter().any(|t| t.actor == peer);
        // A `×` archive button on the hovered or selected chat row (ADR 027 §5).
        let show_close = is_hovered || is_selected;
        let close_w = if show_close { 2 } else { 0 };
        if show_close {
            dm_close_lines.push((lines.len(), ch.id.clone()));
        }
        let name_budget = inner_w.saturating_sub(4 + close_w).max(4);
        let display_name = truncate_ellipsis(&format!("@{peer}"), name_budget);
        let pad_len = inner_w.saturating_sub(4 + close_w + display_name.chars().count());
        let bg = if is_selected && focused {
            Some(Color::Rgb(35, 45, 60))
        } else if is_selected {
            Some(Color::Rgb(28, 32, 40))
        } else if is_hovered {
            Some(Color::Rgb(22, 27, 35))
        } else {
            None
        };
        let with_bg = |mut s: Style| {
            if let Some(c) = bg {
                s = s.bg(c);
            }
            s
        };
        let pointer = if is_selected { "▸ " } else { "  " };
        let name_style = if is_selected {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let (dot, dot_color) = if running {
            ("● ", GanttPhase::from_actor(peer).color())
        } else {
            ("○ ", Color::DarkGray)
        };
        lines.push(Line::from(vec![
            Span::styled(
                pointer,
                with_bg(Style::default().fg(if is_selected && focused {
                    Color::Cyan
                } else {
                    Color::DarkGray
                })),
            ),
            Span::styled(dot, with_bg(Style::default().fg(dot_color))),
            Span::styled(display_name, with_bg(name_style)),
            Span::styled(" ".repeat(pad_len), with_bg(Style::default())),
            Span::styled(
                if show_close { "× " } else { "" },
                with_bg(Style::default().fg(Color::DarkGray)),
            ),
        ]));
    }
    let new_dm_line = lines.len();
    {
        let label = "+ New";
        let key = "^N ";
        let pad_len = inner_w.saturating_sub(2 + label.chars().count() + key.chars().count());
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(label, Style::default().fg(Color::Cyan)),
            Span::raw(" ".repeat(pad_len)),
            Span::styled(key, Style::default().fg(Color::DarkGray)),
        ]));
    }

    // AGENTS section (running agents only, plus sticky focused agent if just finished)
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " AGENTS",
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    )));

    if agents.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (none running)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        let now = app.now();
        for (turn, running) in &agents {
            let item = FeedItem::Agent {
                turn_id: turn.id.clone(),
                actor: turn.actor.clone(),
                running: *running,
            };
            let is_selected =
                matches!(&app.selected_feed, FeedLoadTarget::Agent(sel) if *sel == turn.id);
            let is_hovered = app.hovered_feed_item.as_ref() == Some(&item);
            if is_selected {
                selected_row = Some(lines.len());
            }
            row_items.push((lines.len(), item));

            let right_tag = agent_right_tag(turn, *running, now);
            let right_w = right_tag.chars().count();
            let name_budget = inner_w.saturating_sub(4 + right_w).max(4);
            let raw_actor = agent_display_name(turn);
            let display_actor = truncate_ellipsis(&raw_actor, name_budget);
            let pad_len = inner_w.saturating_sub(4 + display_actor.chars().count() + right_w);

            let bg = if is_selected && focused {
                Some(Color::Rgb(35, 45, 60))
            } else if is_selected {
                Some(Color::Rgb(28, 32, 40))
            } else if is_hovered {
                Some(Color::Rgb(22, 27, 35))
            } else {
                None
            };
            let with_bg = |mut s: Style| {
                if let Some(c) = bg {
                    s = s.bg(c);
                }
                s
            };

            let dot = if *running { "● " } else { "○ " };
            let dot_color = if *running {
                GanttPhase::from_actor(&turn.actor).color()
            } else {
                Color::DarkGray
            };
            let pointer = if is_selected { "▸ " } else { "  " };
            let actor_style = if is_selected {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else if *running {
                Style::default().fg(Color::White)
            } else {
                Style::default().fg(Color::DarkGray)
            };

            lines.push(Line::from(vec![
                Span::styled(
                    pointer,
                    with_bg(Style::default().fg(if is_selected && focused {
                        Color::Cyan
                    } else {
                        Color::DarkGray
                    })),
                ),
                Span::styled(dot, with_bg(Style::default().fg(dot_color))),
                Span::styled(display_actor, with_bg(actor_style)),
                Span::styled(" ".repeat(pad_len), with_bg(Style::default())),
                Span::styled(
                    right_tag,
                    with_bg(Style::default().fg(if *running {
                        Color::Green
                    } else {
                        Color::DarkGray
                    })),
                ),
            ]));
        }
    }

    let visible_h = inner.height as usize;
    let scroll_y = match selected_row {
        Some(row) if row >= visible_h => (row + 1 - visible_h) as u16,
        _ => 0,
    };

    for (line_idx, item) in row_items {
        let scroll = scroll_y as usize;
        if line_idx >= scroll && line_idx < scroll + visible_h {
            let screen_y = inner.y + (line_idx - scroll) as u16;
            hits.modal_feed_rows.push((screen_y, item));
        }
    }
    {
        let scroll = scroll_y as usize;
        if new_dm_line >= scroll && new_dm_line < scroll + visible_h {
            let y = inner.y + (new_dm_line - scroll) as u16;
            hits.new_dm_button = Some(Rect::new(inner.x, y, inner.width, 1));
        }
        for (line, id) in dm_close_lines {
            if line >= scroll && line < scroll + visible_h {
                let y = inner.y + (line - scroll) as u16;
                let x = inner.x + inner.width.saturating_sub(3);
                hits.dm_close_buttons.push((Rect::new(x, y, 3, 1), id));
            }
        }
    }

    let lines_below = lines
        .len()
        .saturating_sub((scroll_y as usize).saturating_add(visible_h));
    frame.render_widget(Paragraph::new(lines).scroll((scroll_y, 0)), inner);
    if area.height >= 2 && area.width >= 4 {
        let hints: &[&str] = if focused && app.selected_dm_peer().is_some() {
            &["↑/↓ select", "x archive"]
        } else if focused {
            &["↑/↓ select"]
        } else {
            &[]
        };
        draw_bottom_border_items(
            frame,
            area.bottom() - 1,
            area.x.saturating_add(1),
            area.width.saturating_sub(2),
            area.x.saturating_add(1),
            hints,
            None,
            lines_below,
        );
    }
}

fn render_feed_view(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    hits.modal_view = Some(area);
    let focused = !app.tabs_focused && app.channels_focus == ChannelsFocus::View;

    match &app.selected_feed {
        FeedLoadTarget::Channel(cid) => {
            let active_build = app.active_channel_build();
            let active_receipt = app.active_channel_receipt();
            let show_receipt = app.feed_receipt_view && active_receipt.is_some();

            let title_budget = (area.width as usize).saturating_sub(4);
            let label = if show_receipt {
                let suffix = " [Verify Receipt]";
                let prefix = format!("#{cid}");
                if display_width(&prefix) + display_width(suffix) <= title_budget {
                    format!("{prefix}{suffix}")
                } else {
                    let prefix_budget = title_budget.saturating_sub(display_width(suffix)).max(6);
                    format!("{}{suffix}", truncate_display_width(&prefix, prefix_budget))
                }
            } else if let Some(peer) = app.selected_dm_peer() {
                match app.dm_agent_model_label(peer) {
                    Some(model) => format!("@{peer} · {model}"),
                    None => format!("@{peer}"),
                }
            } else {
                format!("#{cid}")
            };

            // Clickable receipt badge; the key shown is the one that works from this focus.
            let receipt_badge = active_receipt.map(|_| {
                if show_receipt {
                    "v messages"
                } else if app.is_feed_channel_composer_active() {
                    "^R receipt"
                } else {
                    "v receipt"
                }
            });
            let outer_border_style = pane_border_style(focused);
            let block = pane_block(label, focused);
            let inner = block.inner(area);
            frame.render_widget(block, area);

            if inner.width < 4 || inner.height < 1 {
                return;
            }

            let right_border_x = area.x.saturating_add(area.width.saturating_sub(1));
            let bottom_y = area.y.saturating_add(area.height.saturating_sub(1));
            let internal_div_style = Style::default().fg(Color::DarkGray);

            let (content_area, top_junction_y, top_junction_style) = if let Some(build) =
                active_build
                && inner.height >= 5
            {
                let split = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Length(3), Constraint::Min(1)])
                    .split(inner);
                let hdr_padded = Rect::new(
                    split[0].x.saturating_add(1),
                    split[0].y,
                    split[0].width.saturating_sub(2),
                    2,
                );
                let (hdr_lines, ticket_link) = build_feed_header_lines_linked(
                    build,
                    active_receipt,
                    hdr_padded.width as usize,
                );
                frame.render_widget(
                    Paragraph::new(hdr_lines.into_iter().take(2).collect::<Vec<_>>()),
                    hdr_padded,
                );
                if !show_receipt && let Some((col, width, ticket_id)) = ticket_link {
                    let x = hdr_padded.x.saturating_add(col as u16);
                    let w = (width as u16).min(hdr_padded.right().saturating_sub(x));
                    if w > 0 {
                        let group = hits.next_link_group;
                        hits.next_link_group += 1;
                        hits.ticket_links.push(TicketLinkHit {
                            rect: Rect::new(x, hdr_padded.y, w, 1),
                            target: LinkTarget::Ticket(ticket_id),
                            owner: LinkOwner::Channel(cid.clone()),
                            group,
                        });
                    }
                }
                let div_y = split[0].y.saturating_add(2);
                put_border_cell(frame, area.x, div_y, "├", outer_border_style);
                for x in split[0].x..split[0].x.saturating_add(split[0].width) {
                    put_border_cell(frame, x, div_y, "─", internal_div_style);
                }
                put_border_cell(frame, right_border_x, div_y, "┤", outer_border_style);
                (split[1], div_y, internal_div_style)
            } else {
                (inner, area.y, outer_border_style)
            };

            if show_receipt && let Some(loaded) = active_receipt {
                let padded = Rect::new(
                    content_area.x.saturating_add(1),
                    content_area.y,
                    content_area.width.saturating_sub(2),
                    content_area.height,
                );
                let mut lines =
                    LinkedLines::from_lines(render_receipt_lines(loaded, app.display_tz));
                lines.set_block(BlockKey::Whole.id());
                let metrics = render_scrollable_lines(
                    frame,
                    padded,
                    lines,
                    app.feed_scroll,
                    app.feed_follow_bottom,
                    Some((
                        SelectPane::FeedView(FeedViewKind::Receipt(cid.clone())),
                        content_area,
                    )),
                    hits,
                );
                hits.modal_view_max_scroll = metrics.max_scroll;

                let mut hint_parts: Vec<&str> = Vec::new();
                if focused && metrics.max_scroll > 0 {
                    hint_parts.push("↑/↓ scroll");
                }
                hint_parts.extend(receipt_badge);
                hits.receipt_toggle = draw_bottom_border_items(
                    frame,
                    bottom_y,
                    area.x.saturating_add(1),
                    area.width.saturating_sub(2),
                    area.x.saturating_add(1),
                    &hint_parts,
                    receipt_badge,
                    metrics.lines_below,
                )
                .map(|r| (r, cid.clone()));
            } else {
                let is_general = cid == "general";
                let pinned_text = if app.loaded_channel_id.as_deref() == Some(cid.as_str()) {
                    app.loaded_channel_pinned_summary
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                } else {
                    None
                };
                let build_overrides = (!is_general)
                    .then(|| {
                        app.loaded_channel_build
                            .as_ref()
                            .and_then(|b| build_overrides_summary(app, &b.slug))
                    })
                    .flatten();
                let has_pinned = pinned_text.is_some()
                    || build_overrides.is_some()
                    || (is_general
                        && (!app.runner_overrides.is_empty()
                            || !app.build_runner_overrides.is_empty()
                            || !app.spawn_runner_overrides.is_empty()
                            || app.director_fallback_hold.is_some()));

                if has_pinned && area.width >= FEED_SIDE_BY_SIDE_MIN_WIDTH {
                    let split = Layout::default()
                        .direction(Direction::Horizontal)
                        .constraints([
                            Constraint::Percentage(56),
                            Constraint::Length(1),
                            Constraint::Min(20),
                        ])
                        .split(content_area);
                    let feed_col = split[0];
                    let div_col = split[1];
                    let pinned_col = split[2];

                    let div_x = div_col.x;
                    put_border_cell(frame, div_x, top_junction_y, "┬", top_junction_style);
                    for y in div_col.y..div_col.y.saturating_add(div_col.height) {
                        put_border_cell(frame, div_x, y, "│", internal_div_style);
                    }
                    put_border_cell(frame, div_x, bottom_y, "┴", outer_border_style);

                    render_feed_channel_column(
                        frame,
                        feed_col,
                        app,
                        hits,
                        is_general,
                        focused,
                        area.x,
                        outer_border_style,
                        div_x,
                        internal_div_style,
                    );
                    let pinned_metrics = render_feed_channel_pinned(
                        frame,
                        pinned_col,
                        app,
                        hits,
                        is_general,
                        pinned_text,
                    );

                    hits.receipt_toggle = draw_bottom_border_items(
                        frame,
                        bottom_y,
                        pinned_col.x,
                        pinned_col.width,
                        pinned_col.x,
                        receipt_badge.as_slice(),
                        receipt_badge,
                        pinned_metrics.lines_below,
                    )
                    .map(|r| (r, cid.clone()));
                } else if has_pinned && content_area.height >= 7 {
                    let pinned_rows = prewrap_rows(
                        feed_channel_pinned_lines(
                            app,
                            is_general,
                            pinned_text,
                            content_area.width.saturating_sub(2) as usize,
                        ),
                        content_area.width.saturating_sub(2) as usize,
                    )
                    .lines
                    .len();
                    let split = Layout::default()
                        .direction(Direction::Vertical)
                        .constraints([
                            Constraint::Length(stacked_pinned_height(
                                pinned_rows,
                                content_area.height,
                                36,
                            )),
                            Constraint::Length(1),
                            Constraint::Min(4),
                        ])
                        .split(content_area);
                    let pinned_area = split[0];
                    let div_row = split[1];
                    let feed_area = split[2];

                    put_border_cell(frame, area.x, div_row.y, "├", outer_border_style);
                    for x in div_row.x..div_row.x.saturating_add(div_row.width) {
                        put_border_cell(frame, x, div_row.y, "─", internal_div_style);
                    }
                    put_border_cell(frame, right_border_x, div_row.y, "┤", outer_border_style);

                    let pinned_metrics = render_feed_channel_pinned(
                        frame,
                        pinned_area,
                        app,
                        hits,
                        is_general,
                        pinned_text,
                    );
                    if pinned_metrics.lines_below > 0 {
                        draw_bottom_border_items(
                            frame,
                            div_row.y,
                            div_row.x,
                            div_row.width,
                            div_row.x,
                            &[],
                            None,
                            pinned_metrics.lines_below,
                        );
                    }
                    render_feed_channel_column(
                        frame,
                        feed_area,
                        app,
                        hits,
                        is_general,
                        focused,
                        area.x,
                        outer_border_style,
                        right_border_x,
                        outer_border_style,
                    );

                    hits.receipt_toggle = draw_bottom_border_items(
                        frame,
                        bottom_y,
                        area.x.saturating_add(1),
                        area.width.saturating_sub(2),
                        area.x.saturating_add(1),
                        receipt_badge.as_slice(),
                        receipt_badge,
                        0,
                    )
                    .map(|r| (r, cid.clone()));
                } else {
                    render_feed_channel_column(
                        frame,
                        content_area,
                        app,
                        hits,
                        is_general,
                        focused,
                        area.x,
                        outer_border_style,
                        right_border_x,
                        outer_border_style,
                    );

                    hits.receipt_toggle = draw_bottom_border_items(
                        frame,
                        bottom_y,
                        area.x.saturating_add(1),
                        area.width.saturating_sub(2),
                        area.x.saturating_add(1),
                        receipt_badge.as_slice(),
                        receipt_badge,
                        0,
                    )
                    .map(|r| (r, cid.clone()));
                }
            }
        }
        FeedLoadTarget::Agent(turn_id) => {
            let now = app.now();
            let (title, meta_line) = if let Some(turn) = &app.loaded_agent_turn {
                let running = turn.ended_at.is_none();
                let state = if running {
                    format!("RUNNING · {}", format_elapsed(&turn.started_at, now))
                } else {
                    format!(
                        "DONE · {:.1}s",
                        turn.duration_ms.unwrap_or(0) as f64 / 1000.0
                    )
                };
                let mode_str = if app.agent_raw_mode { "raw" } else { "parsed" };
                let title = format!("@{} [{state} · {mode_str}]", turn.actor);
                // Live totals stand in until the turn records its final count.
                let tok = turn
                    .total_tokens
                    .or(if running {
                        app.loaded_agent_live_tokens
                    } else {
                        None
                    })
                    .map(|t| format!(" · tokens: {t}"))
                    .unwrap_or_default();
                let ovr = turn
                    .override_label()
                    .map(|s| format!(" · override: {s}"))
                    .unwrap_or_default();
                let args = if turn.runner_args.is_empty() {
                    String::new()
                } else {
                    format!(" · args: {}", turn.runner_args.join(" "))
                };
                let meta = format!(
                    "runner: {} · model: {}{args}{tok}{ovr}",
                    turn.runner,
                    turn.model.as_deref().unwrap_or("default"),
                );
                (title, meta)
            } else {
                (
                    format!("@agent ({turn_id})"),
                    "turn transcript unavailable".to_string(),
                )
            };

            let raw_hint = if app.agent_raw_mode {
                "r parsed"
            } else {
                "r raw"
            };
            let block = pane_block(title, focused).padding(Padding::horizontal(1));
            let inner = block.inner(area);
            frame.render_widget(block, area);

            if inner.width < 4 || inner.height < 1 {
                return;
            }

            let prelude = BlockKey::Static("prelude").id();
            let mut lines = LinkedLines::default();
            lines.push_line_meta(
                Line::from(Span::styled(
                    meta_line,
                    Style::default().fg(Color::DarkGray),
                )),
                RowMeta {
                    block: prelude,
                    ..RowMeta::default()
                },
            );
            lines.push_line_meta(
                Line::from(Span::styled(
                    "─".repeat(inner.width as usize),
                    Style::default().fg(Color::DarkGray),
                )),
                RowMeta {
                    block: prelude,
                    ..RowMeta::decor()
                },
            );
            let placeholder = |text: &'static str| -> (Line<'static>, RowMeta) {
                (
                    Line::from(Span::styled(text, Style::default().fg(Color::DarkGray))),
                    RowMeta {
                        block: BlockKey::Static("empty").id(),
                        ..RowMeta::default()
                    },
                )
            };
            let epoch = app.loaded_agent_epoch;

            if app.agent_raw_mode {
                if app.loaded_agent_raw_lines.is_empty() {
                    let (line, meta) = placeholder("(no raw transcript output yet)");
                    lines.push_line_meta(line, meta);
                } else {
                    for (i, raw) in app.loaded_agent_raw_lines.iter().enumerate() {
                        lines.push_line_meta(
                            Line::from(Span::styled(raw.clone(), Style::default().fg(Color::Gray))),
                            RowMeta {
                                block: BlockKey::Raw(epoch, app.loaded_agent_raw_start + i as u64)
                                    .id(),
                                ..RowMeta::default()
                            },
                        );
                    }
                }
            } else if app.loaded_agent_events.is_empty() {
                let (line, meta) = placeholder("(waiting for live stream events...)");
                lines.push_line_meta(line, meta);
            } else {
                lines.append(super::agent_stream::render_agent_events(
                    &app.loaded_agent_events,
                    app.loaded_agent_events_base,
                    epoch,
                    inner.width as usize,
                    app.display_tz,
                ));
            }

            let pane_rect = Rect::new(
                area.x.saturating_add(1),
                area.y.saturating_add(1),
                area.width.saturating_sub(2),
                area.height.saturating_sub(2),
            );
            let metrics = render_scrollable_lines(
                frame,
                inner,
                lines,
                app.feed_scroll,
                app.feed_follow_bottom,
                Some((
                    SelectPane::FeedView(FeedViewKind::Agent {
                        turn: turn_id.clone(),
                        raw: app.agent_raw_mode,
                    }),
                    pane_rect,
                )),
                hits,
            );
            hits.modal_view_max_scroll = metrics.max_scroll;
            if area.height >= 2 && area.width >= 4 {
                let mut hints: Vec<&str> = Vec::new();
                if focused && metrics.max_scroll > 0 {
                    hints.push("↑/↓ scroll");
                }
                hints.push(raw_hint);
                draw_bottom_border_items(
                    frame,
                    area.bottom() - 1,
                    area.x.saturating_add(1),
                    area.width.saturating_sub(2),
                    area.x.saturating_add(1),
                    &hints,
                    Some(raw_hint),
                    metrics.lines_below,
                );
            }
        }
    }
}

/// Pre-wraps every line of `linked` to `width` so one `Line` is one visual row. Lines that
/// already fit keep their producer metadata; over-wide lines are wrapped with their leading
/// indentation preserved and their ticket links split per row.
fn prewrap_rows(linked: LinkedLines, width: usize) -> LinkedLines {
    let LinkedLines {
        lines,
        links,
        targets,
        meta,
    } = linked;
    debug_assert_eq!(lines.len(), meta.len());
    let width = width.max(1);
    let mut segs_by_line: Vec<Vec<LinkSeg>> = vec![Vec::new(); lines.len()];
    for seg in links {
        if let Some(v) = segs_by_line.get_mut(seg.line) {
            v.push(seg);
        }
    }
    let mut out = LinkedLines {
        targets,
        ..LinkedLines::default()
    };
    for ((line, m), segs) in lines.into_iter().zip(meta).zip(segs_by_line) {
        let base = out.lines.len();
        if line.width() <= width {
            out.links
                .extend(segs.into_iter().map(|seg| LinkSeg { line: base, ..seg }));
            out.push_line_meta(line, m);
            continue;
        }
        // Tag each grapheme with the link covering its column, then wrap.
        let mut tagged: Vec<markdown::TaggedSpan> = Vec::new();
        let mut col = 0usize;
        for span in &line.spans {
            for g in span.styled_graphemes(Style::default()) {
                let link = segs
                    .iter()
                    .find(|seg| col >= seg.col && col < seg.col + seg.width)
                    .map(|seg| seg.link);
                markdown::push_merged_tagged(&mut tagged, g.symbol, g.style, link);
                col += Span::raw(g.symbol).width();
            }
        }
        let wrapped = markdown::wrap_tagged_impl(
            tagged,
            Vec::new(),
            Vec::new(),
            width,
            true,
            m.gutter as usize,
        );
        out.links
            .extend(wrapped.segs.into_iter().map(|seg| LinkSeg {
                line: seg.line + base,
                ..seg
            }));
        for (idx, (row, mut row_meta)) in wrapped.lines.into_iter().zip(wrapped.meta).enumerate() {
            if idx == 0 {
                row_meta.join = m.join;
                row_meta.sep = m.sep.clone();
                row_meta.lead = format!("{}{}", m.lead, row_meta.lead).into();
            }
            row_meta.decor = m.decor;
            row_meta.block = m.block;
            out.push_line_meta(row, row_meta);
        }
    }
    number_blocks(&mut out.meta);
    out
}

/// [`render_scrollable_linked`] for plain lines without links.
fn render_scrollable_lines(
    frame: &mut Frame,
    area: Rect,
    lines: LinkedLines,
    manual_scroll: u16,
    follow_bottom: bool,
    select: Option<(SelectPane, Rect)>,
    hits: &mut HitRegions,
) -> ScrollRenderMetrics {
    render_scrollable_linked(
        frame,
        area,
        lines,
        manual_scroll,
        follow_bottom,
        None,
        select,
        hits,
    )
}

/// Renders a scrollable pane from pre-wrapped rows (one row per visual line, only the visible
/// slice is drawn), records the visible ticket link rects of `linked` for `owner` (none when
/// `owner` is `None`), and, with `select = Some((pane, pane_rect))`, publishes all rows as a
/// [`SelectableHit`] for mouse selection. Returns the scroll metrics for the current frame.
#[allow(clippy::too_many_arguments)]
fn render_scrollable_linked(
    frame: &mut Frame,
    area: Rect,
    linked: LinkedLines,
    manual_scroll: u16,
    follow_bottom: bool,
    owner: Option<&LinkOwner>,
    select: Option<(SelectPane, Rect)>,
    hits: &mut HitRegions,
) -> ScrollRenderMetrics {
    let LinkedLines {
        lines,
        links,
        targets,
        meta,
    } = prewrap_rows(linked, area.width as usize);
    let max_scroll = lines
        .len()
        .saturating_sub(area.height as usize)
        .min(u16::MAX as usize) as u16;
    let scroll_y = if follow_bottom {
        max_scroll
    } else {
        manual_scroll.min(max_scroll)
    } as usize;
    let visible_end = (scroll_y + area.height as usize).min(lines.len());
    let lines_below = lines.len().saturating_sub(visible_end);
    let visible: Vec<Line<'static>> = lines
        .get(scroll_y..visible_end)
        .map(<[Line<'static>]>::to_vec)
        .unwrap_or_default();
    frame.render_widget(Paragraph::new(visible), area);

    if let Some(owner) = owner {
        let base_group = hits.next_link_group;
        hits.next_link_group += targets.len();
        for seg in links {
            let row = seg.line;
            if row < scroll_y || row >= scroll_y + area.height as usize {
                continue;
            }
            let Ok(col) = u16::try_from(seg.col) else {
                continue;
            };
            let x = area.x.saturating_add(col);
            let width =
                (seg.width.min(u16::MAX as usize) as u16).min(area.right().saturating_sub(x));
            if width == 0 {
                continue;
            }
            hits.ticket_links.push(TicketLinkHit {
                rect: Rect::new(x, area.y + (row - scroll_y) as u16, width, 1),
                target: LinkTarget::Ticket(targets[seg.link].clone()),
                owner: owner.clone(),
                group: base_group + seg.link,
            });
        }
    }
    if let Some((pane, pane_rect)) = select {
        hits.selectables.push(SelectableHit {
            pane,
            pane_rect,
            text_rect: area,
            scroll_top: scroll_y,
            max_scroll,
            rows: lines,
            meta,
        });
    }
    ScrollRenderMetrics {
        max_scroll,
        lines_below,
    }
}

/// Computes the dynamic height of an inline channel composer inside its column:
/// 1 content line + 1 top divider row (2 rows total) by default, expanding cleanly as
/// text word-wraps or includes newlines up to a generous cap (~60% of the column, max 13 rows).
fn compute_composer_height(composer: &Composer, col_area: Rect) -> u16 {
    if col_area.height < 4 {
        return 1;
    }
    let text_w = director_input_text_width(col_area.width);
    let content_lines = if composer.is_empty() {
        1
    } else {
        composer.wrap_lines(text_w).len().max(1)
    };
    // +1 row for the attachment chip strip when images are pending.
    let strip = u16::from(composer.has_attachments());
    let desired = (content_lines as u16)
        .saturating_add(strip)
        .saturating_add(1); // +1 for the horizontal divider rule above the composer
    let generous_cap = ((col_area.height as u32 * 60) / 100).clamp(4, 13) as u16;
    let max_h = generous_cap.min(col_area.height.saturating_sub(2).max(2));
    desired.clamp(2, max_h)
}

fn compute_director_input_height(app: &App, col_area: Rect) -> u16 {
    compute_composer_height(app.draft_for("general"), col_area)
}

fn director_input_text_width(box_width: u16) -> usize {
    // Subtract 2 horizontal padding cols + 2 prefix cols (`> ` / `  `) + 1 trailing cursor col
    (box_width as usize).saturating_sub(5).max(8)
}

#[allow(clippy::too_many_arguments)]
fn render_feed_channel_column(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    hits: &mut HitRegions,
    is_general: bool,
    focused: bool,
    left_border_x: u16,
    left_junction_style: Style,
    right_border_x: u16,
    right_junction_style: Style,
) {
    let composer = app.active_feed_composer();
    // Records whose draft the chip/cursor regions below belong to (see `HitRegions`).
    hits.composer_owner = match &app.selected_feed {
        FeedLoadTarget::Channel(cid) => Some(cid.clone()),
        FeedLoadTarget::Agent(_) => None,
    };
    let input_h = compute_composer_height(composer, area);
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(2), Constraint::Length(input_h)])
        .split(area);
    let msg_area = split[0];
    let input_area = split[1];

    let mut metrics = ScrollRenderMetrics::default();
    if msg_area.width >= 4 && msg_area.height >= 1 {
        let padded = Rect::new(
            msg_area.x.saturating_add(1),
            msg_area.y,
            msg_area.width.saturating_sub(2),
            msg_area.height,
        );
        let mut lines = render_message_lines_inner(
            &app.loaded_channel_messages,
            padded.width as usize,
            !is_general,
            app.display_tz,
        );
        let owner = match &app.selected_feed {
            FeedLoadTarget::Channel(cid) => Some(LinkOwner::Channel(cid.clone())),
            FeedLoadTarget::Agent(_) => None,
        };
        let reply_line = match &app.selected_feed {
            FeedLoadTarget::Channel(cid) => {
                let channel = app.channels.iter().find(|c| c.id == *cid);
                // ADR 028: the Lead slug comes from the linked build, falling back to the loaded
                // channel's build (finished builds past the list cap).
                let lead_slug = channel
                    .filter(|c| c.kind == "build")
                    .and_then(|c| c.build_id.as_deref())
                    .and_then(|bid| app.builds.iter().find(|b| b.id == bid))
                    .or_else(|| {
                        app.loaded_channel_build
                            .as_ref()
                            .filter(|_| app.loaded_channel_id.as_deref() == Some(cid.as_str()))
                    })
                    .map(|b| b.slug.as_str());
                reply_responder_for_channel(
                    cid,
                    channel.and_then(|c| c.peer.as_deref()),
                    lead_slug,
                    &app.channel_config,
                )
            }
            .and_then(|r| channel_reply_indicator(app.active_channel_reply_state(), &r.label, app)),
            FeedLoadTarget::Agent(_) => None,
        };
        if let Some(reply_line) = reply_line {
            push_reply_indicator(
                &mut lines,
                reply_line,
                !app.loaded_channel_messages.is_empty(),
            );
        }
        let select = match &app.selected_feed {
            FeedLoadTarget::Channel(cid) => Some((
                SelectPane::FeedView(FeedViewKind::Channel(cid.clone())),
                msg_area,
            )),
            FeedLoadTarget::Agent(_) => None,
        };
        metrics = render_scrollable_linked(
            frame,
            padded,
            lines,
            app.feed_scroll,
            app.feed_follow_bottom,
            owner.as_ref(),
            select,
            hits,
        );
        hits.modal_view_max_scroll = metrics.max_scroll;
    }

    hits.modal_composer_geometry = render_inline_channel_composer(
        frame,
        input_area,
        composer,
        focused,
        hits,
        left_border_x,
        left_junction_style,
        right_border_x,
        right_junction_style,
        metrics.lines_below,
    );
}

/// The Channels-tab `Pinned` pane's lines at `width`: the briefing for `#general`, else a
/// `Pinned` heading, any runner overrides, and the channel's pinned summary.
fn feed_channel_pinned_lines(
    app: &App,
    is_general: bool,
    pinned_text: Option<&str>,
    width: usize,
) -> LinkedLines {
    if is_general {
        build_general_pinned_lines(app, true, width)
    } else {
        let mut out = LinkedLines::from_lines(vec![
            Line::from(Span::styled(
                "Pinned",
                Style::default()
                    .fg(Color::Gray)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
        ]);
        if let Some(summary) = app
            .loaded_channel_build
            .as_ref()
            .and_then(|b| build_overrides_summary(app, &b.slug))
        {
            out.append(LinkedLines::from_lines(vec![
                Line::from(vec![
                    Span::styled("overrides: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(summary, Style::default().fg(Color::Yellow)),
                ]),
                Line::from(""),
            ]));
        }
        if let Some(text) = pinned_text {
            out.append(markdown::render_markdown_linked(
                text,
                "",
                width,
                MarkdownOptions {
                    base_style: Style::default().fg(Color::Gray),
                    allowed_mentions: None,
                    display_tz: app.display_tz,
                },
            ));
        }
        out
    }
}

/// Height for a `Pinned` pane stacked above a channel's messages: its wrapped content, at
/// most `max_pct` percent of `total` rows, so a short summary leaves the rest to messages.
fn stacked_pinned_height(content_rows: usize, total: u16, max_pct: u16) -> u16 {
    let cap = ((u32::from(total) * u32::from(max_pct)) / 100) as u16;
    (content_rows.min(usize::from(u16::MAX)) as u16).clamp(1, cap.max(1))
}

fn render_feed_channel_pinned(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    hits: &mut HitRegions,
    is_general: bool,
    pinned_text: Option<&str>,
) -> ScrollRenderMetrics {
    hits.modal_pinned_pane = Some(area);
    if area.width < 4 || area.height < 1 {
        return ScrollRenderMetrics::default();
    }
    let inner = Rect::new(
        area.x.saturating_add(1),
        area.y,
        area.width.saturating_sub(2),
        area.height,
    );
    if inner.width < 2 || inner.height < 1 {
        return ScrollRenderMetrics::default();
    }

    let mut lines = feed_channel_pinned_lines(app, is_general, pinned_text, inner.width as usize);
    let owner = match &app.selected_feed {
        FeedLoadTarget::Channel(cid) => Some(LinkOwner::Channel(cid.clone())),
        FeedLoadTarget::Agent(_) => None,
    };

    lines.set_block(BlockKey::Whole.id());
    let select = match &app.selected_feed {
        FeedLoadTarget::Channel(cid) => Some((SelectPane::FeedPinned(cid.clone()), area)),
        FeedLoadTarget::Agent(_) => None,
    };
    let metrics = render_scrollable_linked(
        frame,
        inner,
        lines,
        app.feed_pinned_scroll,
        false,
        owner.as_ref(),
        select,
        hits,
    );
    hits.modal_pinned_max_scroll = metrics.max_scroll;
    metrics
}

#[allow(clippy::too_many_arguments)]
fn render_inline_general_composer(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    hits: &mut HitRegions,
    left_border_x: u16,
    left_junction_style: Style,
    right_border_x: u16,
    right_junction_style: Style,
    lines_below: usize,
) {
    hits.director_input_pane = Some(area);
    let focused = !app.tabs_focused && !app.channels_open && app.focus == FocusPane::DirectorInput;
    hits.composer_owner = Some("general".to_string());
    hits.composer_geometry = render_inline_channel_composer(
        frame,
        area,
        app.draft_for("general"),
        focused,
        hits,
        left_border_x,
        left_junction_style,
        right_border_x,
        right_junction_style,
        lines_below,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_inline_channel_composer(
    frame: &mut Frame,
    area: Rect,
    composer: &Composer,
    focused: bool,
    hits: &mut HitRegions,
    left_border_x: u16,
    left_junction_style: Style,
    right_border_x: u16,
    right_junction_style: Style,
    lines_below: usize,
) -> Option<ComposerGeometry> {
    let is_compact = area.height < 2;

    let n_att = composer.attachments().len();
    if is_compact {
        let att_suffix = if n_att > 0 {
            format!(" [+{n_att} img]")
        } else {
            String::new()
        };
        let room = (area.width.saturating_sub(5) as usize).saturating_sub(att_suffix.len());
        let prompt_text = if composer.is_empty() && n_att == 0 {
            "Type a message...".to_string()
        } else {
            format!("{}{att_suffix}", truncate_one_line(composer.text(), room))
        };
        let line = Line::from(vec![
            Span::raw(" "),
            Span::styled(
                "> ",
                Style::default()
                    .fg(if focused {
                        Color::Cyan
                    } else {
                        Color::DarkGray
                    })
                    .add_modifier(if focused {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(
                prompt_text,
                Style::default().fg(if focused {
                    Color::White
                } else {
                    Color::DarkGray
                }),
            ),
        ]);
        frame.render_widget(Paragraph::new(line), area);
        return None;
    }

    let content_h = area.height.saturating_sub(1);
    let show_strip = n_att > 0 && content_h >= 2;

    // Top horizontal rule separating channel feed from the inline composer.
    let sep_y = area.y;
    let sep_style = Style::default().fg(Color::DarkGray);
    put_border_cell(frame, left_border_x, sep_y, "├", left_junction_style);
    for x in area.x..area.x.saturating_add(area.width) {
        put_border_cell(frame, x, sep_y, "─", sep_style);
    }
    put_border_cell(frame, right_border_x, sep_y, "┤", right_junction_style);

    // Subtle inline tag on the divider when unfocused with a draft or collapsed image count.
    let mut rule_tag = String::new();
    if !focused && composer.has_draft() {
        rule_tag.push_str("draft");
    }
    if n_att > 0 && !show_strip {
        if !rule_tag.is_empty() {
            rule_tag.push(' ');
        }
        rule_tag.push_str(&format!("(+{n_att} img)"));
    }
    let mut left_tag_end = area.x;
    if !rule_tag.is_empty() && area.width as usize > rule_tag.len() + 4 {
        let tag_text = format!(" {rule_tag} ");
        let tag_style = Style::default().fg(Color::Gray);
        for (i, ch) in tag_text.chars().enumerate() {
            let x = area.x.saturating_add(1).saturating_add(i as u16);
            if x < area.x.saturating_add(area.width) {
                let mut buf = [0u8; 4];
                put_border_cell(frame, x, sep_y, ch.encode_utf8(&mut buf), tag_style);
                left_tag_end = x.saturating_add(1);
            }
        }
    }
    if lines_below > 0 {
        // Leave at least one `─` between any left-aligned draft/image tag and ` ↓ N `.
        let min_x = if left_tag_end > area.x {
            left_tag_end.saturating_add(1)
        } else {
            area.x
        };
        draw_bottom_border_items(
            frame,
            sep_y,
            area.x,
            area.width,
            min_x,
            &[],
            None,
            lines_below,
        );
    }

    let full_inner = Rect::new(
        area.x.saturating_add(1),
        area.y.saturating_add(1),
        area.width.saturating_sub(2),
        content_h,
    );
    if full_inner.width < 4 || full_inner.height < 1 {
        return None;
    }
    // Text, scrolling, cursor, and click geometry all live strictly above the strip row.
    let inner = if show_strip {
        let strip_rect = Rect::new(
            full_inner.x,
            full_inner.y + full_inner.height - 1,
            full_inner.width,
            1,
        );
        render_attachment_strip(frame, strip_rect, composer, hits);
        Rect::new(
            full_inner.x,
            full_inner.y,
            full_inner.width,
            full_inner.height - 1,
        )
    } else {
        full_inner
    };

    let text_w = director_input_text_width(area.width);
    let visual_lines = composer.wrap_lines(text_w);
    let (cursor_row, cursor_col) = composer.cursor_visual_pos(&visual_lines);

    let visible_h = inner.height as usize;
    let scroll_y = if cursor_row >= visible_h {
        (cursor_row + 1 - visible_h) as u16
    } else {
        0
    };

    let prompt_style = if focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let text_style = if focused {
        Style::default().fg(Color::White)
    } else {
        Style::default().fg(Color::Gray)
    };

    let lines: Vec<Line<'static>> = if composer.is_empty() && !focused {
        vec![Line::from(vec![
            Span::styled("> ", prompt_style),
            Span::styled("Type a message...", Style::default().fg(Color::DarkGray)),
        ])]
    } else {
        visual_lines
            .iter()
            .map(|vl| {
                let prefix = if vl.is_first { "> " } else { "  " };
                Line::from(vec![
                    Span::styled(prefix, prompt_style),
                    Span::styled(vl.text.clone(), text_style),
                ])
            })
            .collect()
    };

    frame.render_widget(Paragraph::new(lines).scroll((scroll_y, 0)), inner);

    // Position the terminal's native cursor directly on the active cell (zero text shift/reflow).
    if focused {
        let visible_row = cursor_row.saturating_sub(scroll_y as usize);
        if visible_row < visible_h {
            let max_x = inner.x.saturating_add(inner.width.saturating_sub(1));
            let cursor_x = inner
                .x
                .saturating_add(2)
                .saturating_add(cursor_col as u16)
                .min(max_x);
            let cursor_y = inner.y.saturating_add(visible_row as u16);
            frame.set_cursor_position(Position::new(cursor_x, cursor_y));
        }
    }

    Some(ComposerGeometry {
        inner_rect: inner,
        text_width: text_w,
        prefix_width: 2,
        scroll_y,
        visual_lines,
    })
}

/// Renders pending attachments as `[name ×]` chips on the composer's bottom inner row and
/// records each `×` hit region.
fn render_attachment_strip(
    frame: &mut Frame,
    area: Rect,
    composer: &Composer,
    hits: &mut HitRegions,
) {
    let names: Vec<&str> = composer
        .attachments()
        .iter()
        .map(|a| a.display_name.as_str())
        .collect();
    let layout = layout_chips(&names, area.width);
    let chip_style = Style::default().fg(Color::Cyan);
    let bracket_style = Style::default().fg(Color::DarkGray);
    let remove_style = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut col = 0u16;
    for chip in &layout.chips {
        if chip.x > col {
            spans.push(Span::raw(" ".repeat((chip.x - col) as usize)));
        }
        spans.push(Span::styled("[", bracket_style));
        spans.push(Span::styled(chip.label.clone(), chip_style));
        spans.push(Span::raw(" "));
        spans.push(Span::styled("×", remove_style));
        spans.push(Span::styled("]", bracket_style));
        col = chip.remove_x + 2;
        hits.attachment_remove
            .push((Rect::new(area.x + chip.remove_x, area.y, 2, 1), chip.idx));
    }
    if let Some((x, marker)) = &layout.overflow {
        if *x > col {
            spans.push(Span::raw(" ".repeat((*x - col) as usize)));
        }
        spans.push(Span::styled(
            marker.clone(),
            Style::default().fg(Color::DarkGray),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Maximum Update modal width.
const UPDATE_MODAL_MAX_WIDTH: u16 = 96;

/// Draws the centered Update modal over the frame (ADR 021 §2): release notes rendered as
/// Markdown (scrollable, with the `↓ N lines` indicator) above right-aligned `[Upgrade]` and
/// `[Cancel]` buttons.
fn render_update_modal(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    let Some(modal) = &app.update_modal else {
        return;
    };
    let w = area.width.saturating_sub(4).min(UPDATE_MODAL_MAX_WIDTH);
    let h = area
        .height
        .saturating_sub(2)
        .min((area.height as u32 * 80 / 100).max(12) as u16);
    if w < 8 || h < 5 {
        return;
    }
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    frame.render_widget(ratatui::widgets::Clear, rect);
    let title = format!(
        " Autobuild Update · {} → {} ",
        sanitize_log_line(&modal.current),
        sanitize_log_line(&modal.update.version)
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(
            title,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    // Last inner row: buttons. One spacer row above it when there is room.
    let buttons_y = inner.bottom().saturating_sub(1);
    let spacer = u16::from(inner.height >= 4);
    let body_h = inner.height.saturating_sub(1 + spacer);
    let pad = u16::from(inner.width >= 6);
    let body = Rect::new(
        inner.x + pad,
        inner.y,
        inner.width.saturating_sub(2 * pad),
        body_h,
    );

    let update = &modal.update;
    let lines = if update.body.trim().is_empty() {
        LinkedLines::from_lines(vec![Line::from(Span::styled(
            format!(
                "Release {} ({})",
                sanitize_log_line(&update.tag),
                sanitize_log_line(&update.html_url)
            ),
            Style::default().fg(Color::White),
        ))])
    } else {
        markdown::render_markdown_linked(
            &update.body,
            "",
            body.width.max(1) as usize,
            MarkdownOptions {
                base_style: Style::default().fg(Color::White),
                allowed_mentions: Some(&[]),
                display_tz: app.display_tz,
            },
        )
    };
    let metrics = if body.height > 0 && body.width > 0 {
        render_scrollable_lines(frame, body, lines, modal.scroll, false, None, hits)
    } else {
        ScrollRenderMetrics::default()
    };
    draw_bottom_border_items(
        frame,
        rect.bottom().saturating_sub(1),
        rect.x + 1,
        rect.width.saturating_sub(2),
        rect.x + 1,
        &[],
        None,
        metrics.lines_below,
    );

    // Buttons, right-aligned with a 1-cell margin.
    let filing = app.update_jobs.filing().is_some();
    let upgrade_label = if filing { "[Filing…]" } else { "[Upgrade]" };
    let cancel_label = "[Cancel]";
    let focused = Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let normal = Style::default().fg(Color::White);
    let upgrade_style = if filing {
        Style::default().fg(Color::DarkGray)
    } else if modal.focus == UpdateButton::Upgrade {
        focused
    } else {
        normal
    };
    let cancel_style = if modal.focus == UpdateButton::Cancel {
        focused
    } else {
        normal
    };
    let up_w = display_width(upgrade_label) as u16;
    let cancel_w = display_width(cancel_label) as u16;
    let total = up_w + 2 + cancel_w + 1;
    let mut upgrade_rect = None;
    let mut cancel_rect = None;
    if inner.height >= 1 && inner.width >= total {
        let x0 = inner.right() - total;
        let up = Rect::new(x0, buttons_y, up_w, 1);
        let cancel = Rect::new(x0 + up_w + 2, buttons_y, cancel_w, 1);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(upgrade_label, upgrade_style))),
            up,
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(cancel_label, cancel_style))),
            cancel,
        );
        upgrade_rect = Some(up);
        cancel_rect = Some(cancel);
    }

    hits.update_modal = Some(UpdateModalHits {
        area: rect,
        body,
        body_max_scroll: metrics.max_scroll,
        upgrade: upgrade_rect,
        cancel: cancel_rect,
    });
}

fn render_footer(frame: &mut Frame, area: Rect, app: &App) {
    let has_receipt = app.channels_open && app.active_channel_receipt().is_some();
    let hints = if app.update_modal.is_some() {
        UPDATE_MODAL_HINTS
    } else if app.tabs_focused {
        "←/→: switch tab  Tab/Enter: focus pane  1-3: jump  q: quit"
    } else if app.is_feed_channel_composer_active() && app.selected_dm_peer().is_some() {
        "Enter: send  Shift+Enter: newline  Ctrl-X: archive  Tab: channels list  Esc: tabs  Ctrl-U: clear"
    } else if app.is_feed_channel_composer_active() {
        if has_receipt {
            "Enter: send  Shift+Enter: newline  Ctrl-R: receipt  Tab: channels list  Esc: tabs  Ctrl-U: clear"
        } else {
            "Enter: send  Shift+Enter: newline  Tab: channels list  Esc: tabs  Ctrl-U: clear"
        }
    } else if has_receipt && !app.tickets_open {
        if app.feed_receipt_view {
            "Tab: pane  v: messages  Esc: tabs  q: quit"
        } else {
            "Tab: pane  v: receipt  Esc: tabs  q: quit"
        }
    } else if app.channels_open || app.tickets_open {
        "Tab: pane  Esc: tabs  q: quit"
    } else if app.focus == FocusPane::DirectorInput {
        "Enter: send  Shift+Enter: newline  Ctrl-V: paste image  Tab: builds  Esc: tabs  Ctrl-U: clear"
    } else {
        "↑/↓: zoom  ←/→: scroll  click: open channel  Tab: #general  Esc: tabs  q: quit"
    };

    // (separator, text, color, is_warning)
    let status = if app.supervisor_stopped {
        Some((" ", "[SUPERVISOR STOPPED]".to_string(), Color::Red, true))
    } else if let Some(err) = &app.last_error {
        Some((" | ", format!("err: {err}"), Color::Red, true))
    } else if let Some(notice) = &app.status_notice {
        let color = if app.status_notice_warn {
            Color::Yellow
        } else {
            Color::Green
        };
        Some((" | ", notice.clone(), color, app.status_notice_warn))
    } else {
        app.supervisor_logs
            .last()
            .map(|l| (" | ", l.message.clone(), Color::DarkGray, false))
    };

    let width = area.width as usize;
    let hints = fit_footer_hints(hints, width);
    let hints = hints.as_str();
    let hint_style = Style::default().fg(Color::DarkGray);
    let mut spans = Vec::new();
    match status {
        None => spans.push(Span::styled(hints, hint_style)),
        Some((sep, text, color, warn)) => {
            let style = Style::default().fg(color);
            let full_w = display_width(hints) + display_width(sep) + display_width(&text);
            if full_w <= width {
                spans.push(Span::styled(hints, hint_style));
                spans.push(Span::styled(format!("{sep}{text}"), style));
            } else if warn {
                // Warnings outrank hints: take the whole row, ellipsized if still too long.
                spans.push(Span::styled(
                    truncate_display_width(&format!(" {text}"), width),
                    style,
                ));
            } else {
                // Info keeps the hints and is ellipsized into the remaining width.
                let room = width.saturating_sub(display_width(hints));
                spans.push(Span::styled(hints, hint_style));
                spans.push(Span::styled(
                    truncate_display_width(&format!("{sep}{text}"), room),
                    style,
                ));
            }
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The leading footer hints (`key: action` entries two spaces apart) that fit in `width`, so a
/// narrow terminal drops whole hints from the end instead of cutting one mid-word.
fn fit_footer_hints(hints: &str, width: usize) -> String {
    if display_width(hints) <= width {
        return hints.to_string();
    }
    let mut out = String::new();
    for entry in hints.split("  ") {
        let candidate = if out.is_empty() {
            entry.to_string()
        } else {
            format!("{out}  {entry}")
        };
        if display_width(&candidate) > width {
            break;
        }
        out = candidate;
    }
    out
}

/// Message-header spans for `author`. External agents (ADR 018 §5) render as a bold sanitized
/// `<name>` (or `agent`) plus a non-bold ` [external]` badge; everyone else is one bold span.
fn author_header_spans(author: &str) -> Vec<Span<'static>> {
    let color = author_color(author);
    if let Some(name) = author.strip_prefix("schedule:") {
        return vec![Span::styled(
            format!("{name} [schedule]"),
            Style::default().fg(Color::DarkGray),
        )];
    }
    if !is_external_agent_actor(author) {
        return vec![Span::styled(
            author.to_string(),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )];
    }
    let name = external_agent_name(author)
        .map(|n| sanitize_log_line(n).trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "agent".to_string());
    vec![
        Span::styled(
            name,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" [external]", Style::default().fg(color)),
    ]
}

fn author_color(author: &str) -> Color {
    if author.starts_with("schedule:") {
        Color::DarkGray
    } else if is_external_agent_actor(author) {
        Color::LightMagenta
    } else if author == "director" {
        Color::Cyan
    } else if author == "user" {
        Color::Yellow
    } else if author == "system" {
        Color::DarkGray
    } else if author.starts_with("lead:") {
        Color::Green
    } else if author.starts_with("planner:") {
        Color::LightCyan
    } else if author.starts_with("plan-reviewer:") || author.starts_with("code-reviewer:") {
        Color::Magenta
    } else if author.starts_with("coder:") || author.starts_with("reconciler:") {
        Color::Blue
    } else if author.starts_with("tester:") {
        Color::LightGreen
    } else {
        Color::White
    }
}

/// `HH:MM` of an RFC 3339 instant in the Board's display zone (never the host's).
fn format_hhmm(rfc3339: &str, tz: Tz) -> String {
    parse_rfc3339_utc(rfc3339)
        .map(|dt| dt.with_timezone(&tz).format("%H:%M").to_string())
        .unwrap_or_else(|| "--:--".to_string())
}

fn format_elapsed(started_rfc3339: &str, now: DateTime<Utc>) -> String {
    let secs = parse_rfc3339_utc(started_rfc3339)
        .map(|dt| (now - dt).num_seconds().max(0))
        .unwrap_or(0);
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

fn truncate_ellipsis(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = input.chars().count();
    if count <= max_chars {
        input.to_string()
    } else if max_chars == 1 {
        "…".to_string()
    } else {
        let mut out: String = input.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

fn truncate_one_line(input: &str, max_chars: usize) -> String {
    let single = input.lines().next().unwrap_or("").trim();
    truncate_ellipsis(single, max_chars)
}

fn display_width(input: &str) -> usize {
    Span::raw(input).width()
}

/// Fits a BUILD-column label into `budget` display columns, returning `(id_part, rest_part)`
/// where `rest_part` carries the leading separator space when an ID is present.
///
/// Invariant: `display_width(id_part) + display_width(rest_part) <= budget`.
fn fit_build_label(ticket_id: Option<&str>, text: &str, budget: usize) -> (String, String) {
    let Some(tid) = ticket_id else {
        return (String::new(), truncate_display_width(text, budget));
    };
    let tid_w = display_width(tid);
    if tid_w + 2 <= budget {
        let rest = truncate_display_width(text, budget - tid_w - 1);
        (tid.to_string(), format!(" {rest}"))
    } else {
        (truncate_display_width(tid, budget), String::new())
    }
}

pub(super) fn truncate_display_width(input: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(input) <= max_width {
        return input.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let limit = max_width - 1;
    let mut out = String::new();
    let mut cur_w = 0usize;
    let mut buf = [0u8; 4];
    for ch in input.chars() {
        let ch_w = display_width(ch.encode_utf8(&mut buf));
        if cur_w + ch_w > limit {
            break;
        }
        out.push(ch);
        cur_w += ch_w;
    }
    out.push('…');
    out
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.2}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

fn build_header_status_badge(status: &str, compact: bool) -> Option<(&'static str, Style)> {
    match status {
        "active" => None,
        "blocked" => Some((
            "BLOCKED",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )),
        "ready_to_merge" => Some((
            if compact { "READY" } else { "READY_TO_MERGE" },
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        "merged" => Some((
            "MERGED",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )),
        "aborted" => Some(("ABORTED", Style::default().fg(Color::DarkGray))),
        _ => None,
    }
}

#[cfg(test)]
fn build_feed_header_lines(
    build: &Build,
    receipt: Option<&LoadedVerifyReceipt>,
    max_width: usize,
) -> Vec<Line<'static>> {
    build_feed_header_lines_linked(build, receipt, max_width).0
}

fn build_feed_header_lines_linked(
    build: &Build,
    receipt: Option<&LoadedVerifyReceipt>,
    max_width: usize,
) -> (Vec<Line<'static>>, Option<(usize, usize, String)>) {
    let (line1, ticket_link) = build_header_line_1(build, max_width);
    (
        vec![
            line1,
            build_header_line_2(build, receipt, max_width),
            Line::from(Span::styled(
                "─".repeat(max_width),
                Style::default().fg(Color::DarkGray),
            )),
        ],
        ticket_link,
    )
}

/// Linked-PR badge text and style (`PR #42 open`): open=Green, draft=DarkGray, merged=Magenta,
/// closed=Red. A URL-only link (custom forge without a recognizable number) renders `PR open`.
fn pr_badge(build: &Build) -> Option<(String, Style)> {
    let label = match (build.pr_number, build.pr_url.as_deref()) {
        (Some(n), _) => format!("PR #{n}"),
        (None, Some(url)) if !url.trim().is_empty() => "PR".to_string(),
        _ => return None,
    };
    let state = build.pr_state.as_deref().unwrap_or("linked");
    let color = match state {
        "open" => Color::Green,
        "draft" => Color::DarkGray,
        "merged" => Color::Magenta,
        "closed" => Color::Red,
        _ => Color::Gray,
    };
    Some((format!("{label} {state}"), Style::default().fg(color)))
}

fn build_header_line_1(
    build: &Build,
    max_width: usize,
) -> (Line<'static>, Option<(usize, usize, String)>) {
    let pr = pr_badge(build);
    let ticket_id = build
        .ticket_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let make_ticket_prefix =
        |with_label: bool| -> (Vec<Span<'static>>, Option<(usize, usize, String)>) {
            let Some(tid) = ticket_id else {
                return (Vec::new(), None);
            };
            let mut spans = Vec::new();
            let mut col = 0usize;
            if with_label {
                let lbl = "ticket: ";
                col += display_width(lbl);
                spans.push(Span::styled(lbl, Style::default().fg(Color::DarkGray)));
            }
            let w = display_width(tid);
            spans.push(Span::styled(
                tid.to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::UNDERLINED),
            ));
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            (spans, Some((col, w, tid.to_string())))
        };
    let with_pr = |mut spans: Vec<Span<'static>>| -> Vec<Span<'static>> {
        if let Some((text, style)) = &pr {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(text.clone(), *style));
        }
        spans
    };
    let make_right = |with_labels: bool, compact_status: bool| -> Vec<Span<'static>> {
        let mut spans = vec![Span::styled(" · ", Style::default().fg(Color::DarkGray))];
        if with_labels {
            spans.push(Span::styled(
                "stage: ",
                Style::default().fg(Color::DarkGray),
            ));
        }
        spans.push(Span::styled(
            build.stage.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));
        if let Some((badge, style)) = build_header_status_badge(&build.status, compact_status) {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(format!("[{badge}]"), style));
        }
        spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        if with_labels {
            spans.push(Span::styled(
                "turns: ",
                Style::default().fg(Color::DarkGray),
            ));
        }
        let turns_color = if build.turns_used >= build.turns_budget {
            Color::Yellow
        } else {
            Color::Gray
        };
        spans.push(Span::styled(
            format!("{}/{}", build.turns_used, build.turns_budget),
            Style::default().fg(turns_color),
        ));
        spans
    };

    let make_left = |branch: String, target: String| -> Vec<Span<'static>> {
        vec![
            Span::styled(
                branch,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" → ", Style::default().fg(Color::DarkGray)),
            Span::styled(target, Style::default().fg(Color::Gray)),
        ]
    };

    // Tier 0: everything plus the PR badge (the first thing dropped under width pressure).
    if pr.is_some() {
        let (mut tier0, link) = make_ticket_prefix(true);
        tier0.extend(make_left(build.branch.clone(), build.target_branch.clone()));
        tier0.extend(with_pr(make_right(true, false)));
        let line0 = Line::from(tier0);
        if line0.width() <= max_width {
            return (line0, link);
        }
    }

    // Tier 1: Full issue + branch -> target + labeled stage & turns
    let (mut tier1, link1) = make_ticket_prefix(true);
    tier1.extend(make_left(build.branch.clone(), build.target_branch.clone()));
    tier1.extend(make_right(true, false));
    let line1 = Line::from(tier1);
    if line1.width() <= max_width {
        return (line1, link1);
    }

    // Tier 2: Drop word labels ("ticket: " / "stage: " / "turns: ") first
    let (mut tier2, link2) = make_ticket_prefix(false);
    tier2.extend(make_left(build.branch.clone(), build.target_branch.clone()));
    tier2.extend(make_right(false, false));
    let line2 = Line::from(tier2);
    if line2.width() <= max_width {
        return (line2, link2);
    }

    // Tier 3: Ellipsize branch by display width, always preserving ticket link, stage, status, turns
    let right_full = make_right(false, false);
    let right_full_w = Line::from(right_full.clone()).width();
    let right = if max_width.saturating_sub(right_full_w) >= 16 {
        right_full
    } else {
        make_right(false, true)
    };
    let right_w = Line::from(right.clone()).width();
    let (ticket_spans, ticket_link) = make_ticket_prefix(false);
    let ticket_w = Line::from(ticket_spans.clone()).width();
    let (mut spans, final_link, left_budget) = if ticket_w > 0 && ticket_w + right_w <= max_width {
        (
            ticket_spans,
            ticket_link,
            max_width.saturating_sub(right_w + ticket_w),
        )
    } else {
        (Vec::new(), None, max_width.saturating_sub(right_w))
    };

    let mut branch_spans = Vec::new();
    let target_w = display_width(&build.target_branch);
    let arrow_w = display_width(" → ");
    if left_budget >= target_w + arrow_w + 4 {
        let branch_budget = left_budget - target_w - arrow_w;
        branch_spans.extend(make_left(
            truncate_display_width(&build.branch, branch_budget),
            build.target_branch.clone(),
        ));
    } else if left_budget >= arrow_w + 6 {
        let target_budget = ((left_budget - arrow_w) / 3).max(4);
        let branch_budget = left_budget.saturating_sub(arrow_w + target_budget).max(2);
        branch_spans.extend(make_left(
            truncate_display_width(&build.branch, branch_budget),
            truncate_display_width(&build.target_branch, target_budget),
        ));
    } else if left_budget >= 4 {
        branch_spans.push(Span::styled(
            truncate_display_width(&build.branch, left_budget),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    }

    if branch_spans.is_empty() {
        if spans.is_empty() {
            // Skip leading " · " separator when nothing fits on the left
            spans.extend(right.into_iter().skip(1));
        } else {
            // Ticket prefix already ends with " · "; drop duplicate separator from right
            spans.extend(right.into_iter().skip(1));
        }
    } else {
        spans.extend(branch_spans);
        spans.extend(right);
    }
    (Line::from(spans), final_link)
}

fn build_header_line_2(
    build: &Build,
    receipt: Option<&LoadedVerifyReceipt>,
    max_width: usize,
) -> Line<'static> {
    let verify_style = match build.verify_status.as_str() {
        "passed" => Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
        "failed" => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        "dirty" => Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
        _ => Style::default().fg(Color::DarkGray),
    };
    let short_sha: Option<String> = build
        .verify_sha
        .as_deref()
        .map(|s| s.chars().take(7).collect());
    let is_stale = match (build.head_sha.as_deref(), build.verify_sha.as_deref()) {
        (Some(h), Some(v)) => h != v,
        _ => false,
    };

    let build_candidate = |verify_label: bool,
                           receipt_label: bool,
                           show_receipt_id: bool,
                           show_clean_tag: bool,
                           show_cmds_word: bool|
     -> Line<'static> {
        let mut spans = Vec::new();
        if verify_label {
            spans.push(Span::styled(
                "verify: ",
                Style::default().fg(Color::DarkGray),
            ));
        }
        spans.push(Span::styled(build.verify_status.clone(), verify_style));
        if let Some(sha) = &short_sha {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(sha.clone(), Style::default().fg(Color::Gray)));
        }
        if is_stale {
            spans.push(Span::styled(
                " (stale)",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        if receipt_label {
            spans.push(Span::styled(
                "receipt: ",
                Style::default().fg(Color::DarkGray),
            ));
        }

        if let Some(loaded) = receipt {
            let r = &loaded.receipt;
            let (outcome_label, outcome_style) = if !r.passed {
                (
                    "FAIL",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                )
            } else if !r.clean {
                (
                    "DIRTY",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                (
                    "PASS",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                )
            };

            let passed_cmds = r.commands.iter().filter(|c| c.exit_code == 0).count();
            let total_cmds = r.commands.len();
            let cmds_text = if show_cmds_word {
                format!("{passed_cmds}/{total_cmds} cmds")
            } else {
                format!("{passed_cmds}/{total_cmds}")
            };

            if show_receipt_id {
                spans.push(Span::styled(r.id.clone(), Style::default().fg(Color::Gray)));
                spans.push(Span::styled(" (", Style::default().fg(Color::DarkGray)));
            }
            spans.push(Span::styled(outcome_label, outcome_style));
            // Avoid redundant "DIRTY · dirty"; show "dirty" on FAIL+dirty, and "clean" when wide.
            if !r.clean && outcome_label != "DIRTY" {
                spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
                spans.push(Span::styled("dirty", Style::default().fg(Color::Yellow)));
            } else if r.clean && show_clean_tag {
                spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
                spans.push(Span::styled("clean", Style::default().fg(Color::Green)));
            }
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(cmds_text, Style::default().fg(Color::Gray)));
            if show_receipt_id {
                spans.push(Span::styled(")", Style::default().fg(Color::DarkGray)));
            }
        } else {
            spans.push(Span::styled("none", Style::default().fg(Color::DarkGray)));
        }

        Line::from(spans)
    };

    // Progressive compaction order: drop receipt ID -> drop receipt label & clean tag ->
    // drop verify label -> drop "cmds" word, always keeping verify status + SHA + (stale) +
    // PASS/FAIL/DIRTY + P/N.
    let tiers = [
        (true, true, true, true, true),
        (true, true, false, true, true),
        (true, false, false, false, true),
        (false, false, false, false, true),
        (false, false, false, false, false),
    ];

    for (v_lbl, r_lbl, r_id, clean_tag, cmds_word) in tiers {
        let candidate = build_candidate(v_lbl, r_lbl, r_id, clean_tag, cmds_word);
        if candidate.width() <= max_width {
            return candidate;
        }
    }
    build_candidate(false, false, false, false, false)
}

fn render_receipt_lines(loaded: &LoadedVerifyReceipt, tz: Tz) -> Vec<Line<'static>> {
    let r = &loaded.receipt;
    let mut lines: Vec<Line<'static>> = Vec::new();

    let (outcome_badge, outcome_style, worktree_note, worktree_style) = if !r.passed {
        (
            "FAIL",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            if r.clean {
                "clean worktree"
            } else {
                "dirty worktree"
            },
            Style::default().fg(if r.clean { Color::Gray } else { Color::Yellow }),
        )
    } else if !r.clean {
        (
            "DIRTY",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            "uncommitted changes",
            Style::default().fg(Color::Yellow),
        )
    } else {
        (
            "PASS",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
            "clean worktree",
            Style::default().fg(Color::Green),
        )
    };

    lines.push(Line::from(vec![
        Span::styled("Receipt ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            r.id.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(format!("[{outcome_badge}]"), outcome_style),
        Span::styled(" · ", Style::default().fg(Color::DarkGray)),
        Span::styled(worktree_note, worktree_style),
    ]));

    let short_commit: String = r.commit_sha.chars().take(10).collect();
    let short_tree: String = r.tree_sha.chars().take(10).collect();
    lines.push(Line::from(vec![
        Span::styled("commit: ", Style::default().fg(Color::DarkGray)),
        Span::styled(short_commit, Style::default().fg(Color::Gray)),
        Span::styled(" · tree: ", Style::default().fg(Color::DarkGray)),
        Span::styled(short_tree, Style::default().fg(Color::Gray)),
        Span::styled(" · ran: ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format_hhmm(&r.created_at, tz),
            Style::default().fg(Color::Gray),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("log: ", Style::default().fg(Color::DarkGray)),
        Span::styled(r.log_path.clone(), Style::default().fg(Color::DarkGray)),
    ]));
    lines.push(Line::from(""));

    let passed_cmds = r.commands.iter().filter(|c| c.exit_code == 0).count();
    let total_cmds = r.commands.len();
    lines.push(Line::from(Span::styled(
        format!("COMMANDS ({passed_cmds}/{total_cmds} passed)"),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )));
    if r.commands.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no commands recorded)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for cmd in &r.commands {
            let ok = cmd.exit_code == 0;
            let (icon, status_color) = if ok {
                ("✓ ", Color::Green)
            } else {
                ("✗ ", Color::Red)
            };
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    icon,
                    Style::default()
                        .fg(status_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("exit {:<2}", cmd.exit_code),
                    Style::default().fg(status_color),
                ),
                Span::styled(
                    format!("  {:>6}  ", format_duration_ms(cmd.duration_ms)),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(cmd.cmd.clone(), Style::default().fg(Color::White)),
            ]));
        }
    }

    lines.push(Line::from(""));
    let mut log_header = vec![Span::styled(
        "LOG EXCERPT",
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )];
    if loaded.log_truncated {
        log_header.push(Span::styled(
            " (tail — earlier lines omitted)",
            Style::default().fg(Color::DarkGray),
        ));
    }
    lines.push(Line::from(log_header));

    if let Some(err) = &loaded.log_error {
        lines.push(Line::from(Span::styled(
            format!("  ({err})"),
            Style::default().fg(Color::Yellow),
        )));
    } else if loaded.log_lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (log file is empty)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for raw in &loaded.log_lines {
            let style = if raw.starts_with("==> $") || raw.starts_with("$ ") {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else if raw.starts_with("--- stderr ---") {
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
            } else if raw.starts_with("<== exit_code=") {
                if raw.contains("exit_code=0") {
                    Style::default().fg(Color::Green)
                } else {
                    Style::default().fg(Color::Red)
                }
            } else if raw.starts_with("[exit ") {
                if raw.starts_with("[exit 0") {
                    Style::default().fg(Color::Green)
                } else {
                    Style::default().fg(Color::Red)
                }
            } else if raw.starts_with("summary: ") {
                if raw.contains("passed=true") && raw.contains("clean=true") {
                    Style::default().fg(Color::Green)
                } else {
                    Style::default().fg(Color::Yellow)
                }
            } else if raw.starts_with("# ") {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(raw.clone(), style),
            ]));
        }
    }

    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::queries::parse_mentions;

    #[test]
    fn header_left_parts_drops_fixture_then_version_under_width_pressure() {
        let v = "2.0.1-alpha.3";
        let tabs = header_tabs_width() + 2;
        let suffix = Some(" 2.0.1-alpha.3".to_string());
        let fixture = Some(" [FIXTURE: update]".to_string());
        let full_w = display_width("Autobuild 2.0.1-alpha.3 [FIXTURE: update]") + tabs;
        let title_w = display_width("Autobuild 2.0.1-alpha.3") + tabs;

        assert_eq!(
            header_left_parts(v, Some("update"), 200),
            (suffix.clone(), fixture.clone())
        );
        assert_eq!(
            header_left_parts(v, Some("update"), full_w),
            (suffix.clone(), fixture.clone())
        );
        assert_eq!(
            header_left_parts(v, Some("update"), full_w - 1),
            (suffix.clone(), None)
        );
        assert_eq!(
            header_left_parts(v, Some("update"), title_w),
            (suffix.clone(), None)
        );
        assert_eq!(
            header_left_parts(v, Some("update"), title_w - 1),
            (None, None)
        );
        assert_eq!(header_left_parts(v, None, title_w), (suffix, None));
        assert_eq!(header_left_parts(v, None, title_w - 1), (None, None));

        // An empty version never yields a stray space; the fixture can still sit after `Autobuild`.
        assert_eq!(header_left_parts("", None, 200), (None, None));
        assert_eq!(header_left_parts("", Some("update"), 200), (None, fixture));
    }

    #[test]
    fn agent_rows_mark_resumed_held_and_finished_turns() {
        let now = Utc::now();
        let mut t = TurnRun {
            id: "trn_b".into(),
            actor: "lead:x".into(),
            started_at: now.to_rfc3339(),
            ..Default::default()
        };
        assert_eq!(agent_display_name(&t), "@lead:x");
        t.resumed_from_turn_id = Some("trn_a".into());
        assert_eq!(agent_display_name(&t), "↻ @lead:x");
        assert!(agent_right_tag(&t, true, now).starts_with(' '));
        assert_ne!(agent_right_tag(&t, true, now), " held");

        t.reconcile_hold = Some("pid 7: environ: Permission denied".into());
        assert_eq!(agent_right_tag(&t, true, now), " held");

        t.reconcile_hold = None;
        t.ended_at = Some(now.to_rfc3339());
        t.outcome = Some("interrupted".into());
        t.outcome_cause = Some("shutdown".into());
        assert_eq!(agent_right_tag(&t, false, now), " interrupted/shutdown");
        t.outcome = None;
        t.outcome_cause = None;
        assert_eq!(agent_right_tag(&t, false, now), " done");
    }
    use crate::board::{CommandResultRecord, VerifyReceipt};
    use crate::tui::palette::{DEFAULT_PULSE_PEAK, DEFAULT_PULSE_TROUGH};
    use chrono::Duration as ChronoDuration;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn sample_build(
        slug: &str,
        status: &str,
        stage: &str,
        head_sha: Option<&str>,
        verify_sha: Option<&str>,
        verify_status: &str,
    ) -> Build {
        Build {
            id: format!("bld_{slug}"),
            slug: slug.to_string(),
            ticket_id: None,
            target_branch: "main-v2".to_string(),
            branch: format!("ab/{slug}"),
            worktree_path: format!("/tmp/{slug}"),
            status: status.to_string(),
            stage: stage.to_string(),
            summary: String::new(),
            head_sha: head_sha.map(str::to_string),
            verify_receipt_id: None,
            verify_sha: verify_sha.map(str::to_string),
            verify_status: verify_status.to_string(),
            blocked_reason: None,
            turns_used: 9,
            turns_budget: 25,
            merge_approved_by: None,
            merge_approved_sha: None,
            merge_approved_at: None,
            pr_url: None,
            pr_number: None,
            pr_state: None,
            pr_head_sha: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:05:00Z".to_string(),
        }
    }

    fn make_message(body: &str) -> Message {
        Message {
            id: 1,
            channel_id: "general".to_string(),
            thread_id: None,
            author: "director".to_string(),
            body: body.to_string(),
            mentions: parse_mentions(body),
            attachments: Vec::new(),
            created_at: "2026-01-01T12:00:00Z".to_string(),
        }
    }

    fn make_reply_message(body: &str, thread_id: i64) -> Message {
        let mut msg = make_message(body);
        msg.id = thread_id + 1;
        msg.thread_id = Some(thread_id);
        msg
    }

    fn inline_md(input: &str, base_style: Style) -> Vec<Span<'static>> {
        markdown::render_inline_markdown(
            input,
            MarkdownOptions {
                base_style,
                allowed_mentions: None,
                ..Default::default()
            },
        )
    }

    fn spans_text(spans: &[Span<'_>]) -> String {
        spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn parse_inline_markdown_styles_bold_code_and_mentions() {
        let base = Style::default().fg(Color::Gray);
        let spans = inline_md(
            "Check **status** in `src/tui/ui.rs` with @lead:t-103-webhook-retry-backoff!",
            base,
        );
        assert_eq!(
            spans_text(&spans),
            "Check status in src/tui/ui.rs with @lead:t-103-webhook-retry-backoff!"
        );

        let bold = spans.iter().find(|s| s.content == "status").unwrap();
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(bold.style.fg, Some(Color::White));

        let code = spans.iter().find(|s| s.content == "src/tui/ui.rs").unwrap();
        assert_eq!(code.style.fg, Some(Color::Yellow));

        let mention = spans
            .iter()
            .find(|s| s.content == "@lead:t-103-webhook-retry-backoff")
            .unwrap();
        assert_eq!(mention.style.fg, Some(Color::Cyan));
        assert!(mention.style.add_modifier.contains(Modifier::BOLD));

        // Trailing punctuation stays plain.
        let last = spans.last().unwrap();
        assert_eq!(last.content, "!");
        assert_eq!(last.style, base);
    }

    #[test]
    fn parse_inline_markdown_precedence_and_nesting() {
        let base = Style::default();

        // Inline code suppresses **bold** and @mention.
        let spans = inline_md("Run `**not bold** @director` now", base);
        let code = spans
            .iter()
            .find(|s| s.content == "**not bold** @director")
            .unwrap();
        assert_eq!(code.style.fg, Some(Color::Yellow));
        assert!(!spans.iter().any(|s| s.style.fg == Some(Color::Cyan)));

        // Multi-backtick code span preserves inner single backticks.
        let spans = inline_md("Use ``a `b` c`` here", base);
        let code = spans.iter().find(|s| s.content == "a `b` c").unwrap();
        assert_eq!(code.style.fg, Some(Color::Yellow));

        // Bold containing inline code (even with `**` inside code) and @mention.
        let spans = inline_md("**ping @user with `x ** y` ok**", base);
        assert_eq!(spans_text(&spans), "ping @user with x ** y ok");
        let mention = spans.iter().find(|s| s.content == "@user").unwrap();
        assert_eq!(mention.style.fg, Some(Color::Cyan));
        assert!(mention.style.add_modifier.contains(Modifier::BOLD));
        let inner_code = spans.iter().find(|s| s.content == "x ** y").unwrap();
        assert_eq!(inner_code.style.fg, Some(Color::Yellow));
        assert!(inner_code.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn parse_inline_markdown_unclosed_and_degenerate_delimiters_lose_zero_chars() {
        let base = Style::default();
        for input in [
            "**unclosed bold",
            "`unclosed code",
            "****",
            "``",
            "** **",
            "2 ** 3 ** 4",
            "foo@example.com",
            "@",
            "@.",
        ] {
            let spans = inline_md(input, base);
            assert_eq!(spans_text(&spans), input, "input `{input}` lost characters");
            assert!(
                spans.iter().all(|s| s.style == base),
                "expected plain style for `{input}`, got {spans:?}"
            );
        }

        // CommonMark backslash escapes and HTML entities decode cleanly.
        assert_eq!(
            spans_text(&inline_md(r"\*literal\* &amp; ok", base)),
            "*literal* & ok"
        );
    }

    #[test]
    fn parse_inline_markdown_matches_board_mention_routing_rules() {
        let base = Style::default();

        // Non-routable tokens must NOT highlight as mentions.
        for input in [
            "@bad/slug",
            "@lead's",
            "@lead—see",
            "user@example.com",
            "**@lead**",
            "foo**@user**",
        ] {
            let spans = inline_md(input, base);
            assert!(
                !spans.iter().any(|s| s.style.fg == Some(Color::Cyan)),
                "unexpected mention highlight in `{input}`: {spans:?}"
            );
        }

        // Routable tokens keep leading/trailing punctuation plain while styling `@handle`.
        let spans = inline_md("Ask (@user), or @director: please.", base);
        assert_eq!(spans_text(&spans), "Ask (@user), or @director: please.");
        let cyan: Vec<&str> = spans
            .iter()
            .filter(|s| s.style.fg == Some(Color::Cyan))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(cyan, vec!["@user", "@director"]);

        // External agent handles (ADR 019): interior `.` highlights, trailing `.` stays plain,
        // and a bare `@external:` is not a mention.
        let spans = inline_md("ping @external:my.bot. and @external: now", base);
        assert_eq!(
            spans_text(&spans),
            "ping @external:my.bot. and @external: now"
        );
        let cyan: Vec<&str> = spans
            .iter()
            .filter(|s| s.style.fg == Some(Color::Cyan))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(cyan, vec!["@external:my.bot"]);
    }

    #[test]
    fn render_message_lines_gates_mentions_and_handles_backtick_and_tilde_fences() {
        let msg_tilde = make_message("~~~text\n@lead **bold**\n~~~\nOutside @director");
        let lines = render_message_lines(&[msg_tilde], 80);

        // Inside ~~~ fence: `@lead` is NOT highlighted cyan, line rendered as fenced code (Yellow).
        let fenced_line = lines
            .iter()
            .find(|l| l.spans.iter().any(|s| s.content.contains("@lead **bold**")))
            .expect("fenced line present");
        assert!(
            !fenced_line
                .spans
                .iter()
                .any(|s| s.style.fg == Some(Color::Cyan))
        );
        assert!(
            fenced_line
                .spans
                .iter()
                .any(|s| s.style.fg == Some(Color::Yellow))
        );

        // Outside fence: routed `@director` IS highlighted cyan.
        let outside_line = lines
            .iter()
            .find(|l| l.spans.iter().any(|s| s.content == "@director"))
            .expect("outside line present");
        assert!(
            outside_line
                .spans
                .iter()
                .any(|s| s.content == "@director" && s.style.fg == Some(Color::Cyan))
        );

        // Unclosed fence in message 1 must NOT bleed into message 2; blockquote-nested
        // fence renders with blockquote bar + code bar and never highlights `@lead` Cyan.
        let m1 = make_message("```\n@lead unclosed");
        let m2 = make_message("> ~~~\n> @lead\n> ~~~\nNow **bold** and @user");
        assert_eq!(m2.mentions, vec!["user"]);
        let lines = render_message_lines(&[m1, m2], 80);
        let bq_fenced_line = lines
            .iter()
            .find(|l| {
                let t = spans_text(&l.spans);
                t.contains("▎ ") && t.contains("│ ") && t.contains("@lead")
            })
            .expect("blockquote fenced line");
        assert!(
            !bq_fenced_line
                .spans
                .iter()
                .any(|s| s.content.contains("@lead") && s.style.fg == Some(Color::Cyan)),
            "blockquote-fenced @lead was not routed by Board and must not be highlighted"
        );
        assert!(
            bq_fenced_line
                .spans
                .iter()
                .any(|s| s.content.contains("@lead") && s.style.fg == Some(Color::Yellow))
        );
        let recovered = lines
            .iter()
            .find(|l| l.spans.iter().any(|s| s.content == "@user"))
            .expect("message 2 line recovered");
        assert!(
            recovered
                .spans
                .iter()
                .any(|s| s.content == "bold" && s.style.add_modifier.contains(Modifier::BOLD))
        );
        assert!(
            recovered
                .spans
                .iter()
                .any(|s| s.content == "@user" && s.style.fg == Some(Color::Cyan))
        );
    }

    #[test]
    fn render_message_lines_preserves_thread_reply_indentation_for_wrapped_blocks() {
        let root = make_message("Root message body");
        let reply = make_reply_message(
            "## Reply Heading\n- Wrapped reply item with several words to force wrapping\n\n```sh\necho ok\n```",
            1,
        );
        let lines = render_message_lines(&[root, reply], 36);
        let rendered: Vec<String> = lines.iter().map(|l| spans_text(&l.spans)).collect();

        let root_body = rendered
            .iter()
            .find(|l| l.contains("Root message"))
            .unwrap();
        assert!(
            root_body.starts_with("  Root"),
            "root indent: {root_body:?}"
        );

        let reply_hdr_idx = rendered
            .iter()
            .position(|l| l.starts_with("  ↳ "))
            .expect("reply header");
        for l in &rendered[reply_hdr_idx + 1..] {
            if !l.is_empty() {
                assert!(
                    l.starts_with("      "),
                    "every non-empty reply body line must preserve 6-space indent: {l:?}"
                );
            }
        }
        for l in &lines[reply_hdr_idx + 1..] {
            assert!(
                l.width() <= 36,
                "reply line overflowed 36 cols: {:?}",
                spans_text(&l.spans)
            );
        }
    }

    #[test]
    fn briefing_pane_keeps_structured_headers_and_renders_gfm_inline_markdown() {
        let mut app = App::new(None);
        app.director_briefing = Some(
            "NEEDS YOUR INPUT\n1. Review *italic* and ~~old~~ [spec](https://example.com) with @user\n\nFYI\n- **Done** `cargo test` in build-<slug>".to_string(),
        );
        let buf = render_app_buffer(&app, 120, 32);
        let text = buffer_to_string(&buf);
        assert!(text.contains("NEEDS YOUR INPUT"), "missing header:\n{text}");
        assert!(
            text.contains("1. Review italic and old spec")
                && text.contains("(https://example.com) with @user"),
            "missing formatted item:\n{text}"
        );
        assert!(text.contains("FYI"), "missing FYI header:\n{text}");
        assert!(
            text.contains("• Done cargo test in build-<slug>"),
            "missing FYI bullet:\n{text}"
        );

        // Verify NEEDS YOUR INPUT keeps Red+Bold styling and `1.` keeps Yellow+Bold styling.
        let hdr_pos = find_substring_pos(&buf, "NEEDS YOUR INPUT").unwrap();
        let hdr_cell = buf.cell(hdr_pos).unwrap();
        assert_eq!(hdr_cell.fg, Color::Red);
        assert!(hdr_cell.modifier.contains(Modifier::BOLD));

        let num_pos = find_substring_pos(&buf, "1. Review").unwrap();
        let num_cell = buf.cell(num_pos).unwrap();
        assert_eq!(num_cell.fg, Color::Yellow);
        assert!(num_cell.modifier.contains(Modifier::BOLD));

        let italic_pos = find_substring_pos(&buf, "italic").unwrap();
        assert!(
            buf.cell(italic_pos)
                .unwrap()
                .modifier
                .contains(Modifier::ITALIC)
        );

        let strike_pos = find_substring_pos(&buf, "old").unwrap();
        assert!(
            buf.cell(strike_pos)
                .unwrap()
                .modifier
                .contains(Modifier::CROSSED_OUT)
        );
    }

    #[test]
    fn briefing_shows_runner_overrides_and_fallback_hold_only_when_present() {
        let mut app = App::new(None);
        app.director_briefing = Some("FYI\n- all quiet".to_string());
        let text = buffer_to_string(&render_app_buffer(&app, 140, 32));
        assert!(!text.contains("overrides:"), "hidden when empty:\n{text}");
        assert!(!text.contains("fallback hold"), "{text}");

        let row = |scope: &str, set_by: &str| crate::board::RunnerOverride {
            scope: scope.into(),
            runner: "codex".into(),
            model: None,
            args: Vec::new(),
            expires_at: None,
            set_by: set_by.into(),
            reason: String::new(),
            created_at: "2026-01-01T00:00:00Z".into(),
            source_turn_id: None,
            activated_at: Some("2026-01-01T00:00:00Z".into()),
            pending_ttl_seconds: None,
        };
        let mut pending = row("director", "system");
        pending.activated_at = None;
        pending.pending_ttl_seconds = Some(1800);
        app.runner_overrides = vec![row("coder", "director"), pending];
        app.director_fallback_hold = Some(crate::runner_overrides::DirectorFallbackHold {
            until: "2099-01-01T00:00:00+00:00".into(),
            timer_id: Some("tmr_hold".into()),
        });
        let buf = render_app_buffer(&app, 140, 32);
        let text = buffer_to_string(&buf);
        assert!(
            text.contains("overrides: coder→codex · director→codex (system, pending)"),
            "{text}"
        );
        assert!(
            text.contains("Director fallback hold until 2099-01-01T00:00:00+00:00")
                && text.contains("(timer tmr_hold)"),
            "{text}"
        );
        assert!(
            text.contains("all quiet"),
            "briefing still rendered:\n{text}"
        );
        let pos = find_substring_pos(&buf, "coder→codex").unwrap();
        assert_eq!(buf.cell(pos).unwrap().fg, Color::Yellow);
    }

    fn build_override_row(
        slug: &str,
        scope: &str,
        model: &str,
    ) -> crate::board::BuildRunnerOverride {
        crate::board::BuildRunnerOverride {
            build: slug.to_string(),
            build_id: format!("bld_{slug}"),
            scope: scope.to_string(),
            runner: None,
            model: Some(model.to_string()),
            args: None,
            expires_at: None,
            set_by: "director".to_string(),
            reason: String::new(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    fn spawn_override_item(
        slug: &str,
        role: &str,
        model: &str,
    ) -> crate::runner_overrides::SpawnOverrideItem {
        crate::runner_overrides::SpawnOverrideItem {
            build: slug.to_string(),
            role: role.to_string(),
            job_id: format!("job_{slug}_{role}"),
            requested: crate::runner_overrides::PartialRunnerOverride {
                model: Some(model.to_string()),
                ..Default::default()
            },
        }
    }

    /// Per-build rows + per-spawn jobs on builds `a` (ticket `T-1`) and sibling `c` (no ticket).
    fn app_with_build_overrides() -> App {
        let mut app = App::new(None);
        let mut a = sample_build("a", "active", "coding", None, None, "none");
        a.ticket_id = Some("T-1".to_string());
        let c = sample_build("c", "active", "coding", None, None, "none");
        app.builds = vec![a, c];
        app.build_runner_overrides = vec![
            build_override_row("a", "default", "bm"),
            build_override_row("c", "default", "cx-sibling"),
        ];
        app.spawn_runner_overrides = vec![
            spawn_override_item("a", "coder", "jm"),
            spawn_override_item("c", "tester", "cjob-sibling"),
        ];
        app
    }

    #[test]
    fn build_channel_pinned_shows_only_its_own_build_overrides() {
        let mut app = app_with_build_overrides();
        app.channels_open = true;
        app.selected_feed = FeedLoadTarget::Channel("a".to_string());
        app.loaded_channel_id = Some("a".to_string());
        app.loaded_channel_build = app.builds.iter().find(|b| b.slug == "a").cloned();
        app.loaded_channel_messages = vec![make_message("Hello")];

        // No pinned summary: the override line alone opens the Pinned pane.
        let buf = render_app_buffer(&app, 160, 32);
        let text = buffer_to_string(&buf);
        assert!(text.contains("Pinned"), "missing Pinned pane:\n{text}");
        assert!(
            text.contains("overrides: default→bm · coder job→jm"),
            "build-scoped summary drops the build prefix:\n{text}"
        );
        assert!(
            !text.contains("cx-sibling") && !text.contains("cjob-sibling"),
            "sibling build overrides leak into #a:\n{text}"
        );
        assert!(
            !text.contains("a/default") && !text.contains("T-1/"),
            "{text}"
        );
        let pos = find_substring_pos(&buf, "default→bm").unwrap();
        assert_eq!(buf.cell(pos).unwrap().fg, Color::Yellow);

        // Alongside a pinned summary, both render.
        app.loaded_channel_pinned_summary = Some("Stage: coding".to_string());
        let text = buffer_to_string(&render_app_buffer(&app, 160, 32));
        assert!(
            text.contains("overrides: default→bm · coder job→jm") && text.contains("Stage: coding"),
            "{text}"
        );

        // A build with no overrides of its own shows no override line.
        app.build_runner_overrides.retain(|o| o.build != "a");
        app.spawn_runner_overrides.retain(|j| j.build != "a");
        let text = buffer_to_string(&render_app_buffer(&app, 160, 32));
        assert!(!text.contains("overrides:"), "{text}");
    }

    #[test]
    fn general_pinned_labels_build_overrides_by_ticket_id() {
        let mut app = app_with_build_overrides();
        app.director_briefing = Some("FYI\n- all quiet".to_string());
        app.runner_overrides = vec![crate::board::RunnerOverride {
            scope: "coder".into(),
            runner: "codex".into(),
            model: None,
            args: Vec::new(),
            expires_at: None,
            set_by: "director".into(),
            reason: String::new(),
            created_at: "2026-01-01T00:00:00Z".into(),
            source_turn_id: None,
            activated_at: Some("2026-01-01T00:00:00Z".into()),
            pending_ttl_seconds: None,
        }];
        let expected = "overrides: coder→codex · T-1/default→bm · c/default→cx-sibling · \
                        T-1/coder job→jm · c/tester job→cjob-sibling";

        // Dashboard briefing.
        let text = buffer_to_string(&render_app_buffer(&app, 300, 40));
        assert!(text.contains(expected), "{text}");
        assert!(
            !text.contains("a/default"),
            "ticket ID replaces the slug:\n{text}"
        );

        // Channels `#general` Pinned pane.
        app.channels_open = true;
        app.selected_feed = FeedLoadTarget::Channel("general".to_string());
        app.loaded_channel_id = Some("general".to_string());
        let text = buffer_to_string(&render_app_buffer(&app, 300, 40));
        assert!(text.contains(expected), "{text}");

        // Build and spawn layers alone (no repo rows) still surface the line.
        app.runner_overrides.clear();
        let text = buffer_to_string(&render_app_buffer(&app, 300, 40));
        assert!(
            text.contains("overrides: T-1/default→bm · c/default→cx-sibling"),
            "{text}"
        );
    }

    #[test]
    fn agent_view_meta_shows_runner_args_and_override_provenance() {
        let mut app = App::new(None);
        app.channels_open = true;
        app.selected_feed = FeedLoadTarget::Agent("turn_1".to_string());
        app.loaded_agent_turn = Some(TurnRun {
            id: "turn_1".to_string(),
            actor: "coder:a".to_string(),
            build_id: Some("bld_a".to_string()),
            runner: "codex".to_string(),
            model: Some("m2".to_string()),
            started_at: "2026-01-01T12:00:00Z".to_string(),
            ended_at: Some("2026-01-01T12:00:10Z".to_string()),
            duration_ms: Some(10_000),
            override_scope: Some("coder".to_string()),
            runner_args: vec!["--bcoder".to_string(), "--y z".to_string()],
            override_layers: Some(crate::runner_overrides::OverrideLayers {
                v: crate::runner_overrides::OVERRIDE_LAYERS_VERSION,
                build: vec!["default".to_string(), "coder".to_string()],
                spawn: Some(crate::runner_overrides::PartialRunnerOverride {
                    model: Some("m2".to_string()),
                    ..Default::default()
                }),
            }),
            ..Default::default()
        });
        let text = buffer_to_string(&render_app_buffer(&app, 200, 32));
        assert!(
            text.contains(
                "runner: codex · model: m2 · args: --bcoder --y z · \
                 override: spawn ← build coder ← build default ← repo coder"
            ),
            "{text}"
        );

        // A plain config launch shows neither args nor provenance.
        let turn = app.loaded_agent_turn.as_mut().unwrap();
        turn.override_scope = None;
        turn.override_layers = None;
        turn.runner_args.clear();
        let text = buffer_to_string(&render_app_buffer(&app, 200, 32));
        assert!(text.contains("runner: codex · model: m2"), "{text}");
        assert!(
            !text.contains("args:") && !text.contains("override:"),
            "{text}"
        );
    }

    #[test]
    fn feed_view_renders_single_line_and_multiline_markdown_pinned_summaries() {
        use super::super::data::TuiChannelSummary;

        let mut app = App::new(None);
        app.channels_open = true;
        app.channels = vec![TuiChannelSummary {
            id: "demo".to_string(),
            kind: "build".to_string(),
            build_id: None,
            pinned_summary: Some("Stage: **coding** | see [plan](https://example.com)".to_string()),
            peer: None,
            archived_at: None,
        }];
        app.selected_feed = FeedLoadTarget::Channel("demo".to_string());
        app.loaded_channel_id = Some("demo".to_string());
        app.loaded_channel_pinned_summary =
            Some("Stage: **coding** | see [plan](https://example.com)".to_string());

        let single = buffer_to_string(&render_app_buffer(&app, 120, 24));
        assert!(
            single.contains("Pinned")
                && single.contains("Stage: coding | see plan")
                && single.contains("https://example.com"),
            "expected side-by-side pinned summary:\n{single}"
        );

        // Multi-line pinned summary uses block renderer under `Pinned`.
        app.loaded_channel_pinned_summary =
            Some("## Build Summary\n- [x] Plan approved\n- [ ] Coding".to_string());
        let multi = buffer_to_string(&render_app_buffer(&app, 120, 24));
        assert!(multi.contains("Pinned"), "missing Pinned header:\n{multi}");
        assert!(
            multi.contains("Build Summary") && !multi.contains("## Build Summary"),
            "expected rendered heading in multi-line pinned summary:\n{multi}"
        );
        assert!(
            multi.contains("[x] Plan approved") && multi.contains("[ ] Coding"),
            "expected rendered tasklist in multi-line pinned summary:\n{multi}"
        );
    }

    #[test]
    fn parse_inline_markdown_multibyte_utf8_and_linear_pathological_runtime() {
        let base = Style::default();
        let utf8 = "✓ **héllo 🚀** `cödé — 日本語` @lead:t-1 — café";
        let spans = inline_md(utf8, base);
        assert_eq!(
            spans_text(&spans),
            "✓ héllo 🚀 cödé — 日本語 @lead:t-1 — café"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "héllo 🚀" && s.style.add_modifier.contains(Modifier::BOLD))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "cödé — 日本語" && s.style.fg == Some(Color::Yellow))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "@lead:t-1" && s.style.fg == Some(Color::Cyan))
        );

        let pathological_bold = "** ".repeat(5000);
        // Unmatched backtick runs of distinct lengths (1..=80) stay literal and finish in O(n).
        let pathological_unmatched_code: String =
            (1..=80).map(|n| format!("{} ", "`".repeat(n))).collect();
        let pathological_unclosed = "**word ".repeat(3000);
        let started = std::time::Instant::now();
        assert_eq!(
            spans_text(&inline_md(&pathological_bold, base)),
            pathological_bold.trim_end()
        );
        assert_eq!(
            spans_text(&inline_md(&pathological_unmatched_code, base)),
            pathological_unmatched_code.trim_end()
        );
        assert_eq!(
            spans_text(&inline_md(&pathological_unclosed, base)),
            pathological_unclosed.trim_end()
        );
        assert!(
            started.elapsed().as_secs() < 2,
            "pathological inline markdown parsing took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn follow_bottom_displays_full_long_wrapping_final_markdown_block_without_clipping() {
        let backend = TestBackend::new(34, 10);
        let mut terminal = Terminal::new(backend).unwrap();

        let msgs = vec![
            make_message("Earlier message 1\n\nEarlier message 2\n\nEarlier message 3"),
            make_message(
                "```rust\nlet k = 1;\n```\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\nLong wrapping **final** line with `inline_code_token` and @director ending_marker_xyz",
            ),
        ];
        let lines = render_message_lines(&msgs, 34);

        terminal
            .draw(|frame| {
                let area = frame.area();
                let mut hits = HitRegions::default();
                let _ = render_scrollable_lines(
                    frame,
                    area,
                    LinkedLines::from_lines(lines.clone()),
                    0,
                    true,
                    None,
                    &mut hits,
                );
            })
            .unwrap();

        let buf = terminal.backend().buffer();
        let mut rendered = String::new();
        for y in 0..10 {
            for x in 0..34 {
                if let Some(cell) = buf.cell((x, y)) {
                    rendered.push_str(cell.symbol());
                }
            }
            rendered.push('\n');
        }
        assert!(
            rendered.contains("inline_code_token"),
            "missing wrapped middle token:\n{rendered}"
        );
        assert!(
            rendered.contains("@director"),
            "missing wrapped mention:\n{rendered}"
        );
        assert!(
            rendered.contains("ending_marker_xyz"),
            "follow_bottom clipped the tail of the final wrapped block:\n{rendered}"
        );
    }

    #[test]
    fn build_header_pr_badge_colors_and_drops_first_under_width_pressure() {
        let mut b = sample_build("feat", "active", "coding", None, None, "none");
        let plain = line_text(&build_header_line_1(&b, 120).0);
        assert!(!plain.contains("PR #"), "{plain}");

        for (state, color) in [
            ("open", Color::Green),
            ("draft", Color::DarkGray),
            ("merged", Color::Magenta),
            ("closed", Color::Red),
        ] {
            b.pr_number = Some(42);
            b.pr_state = Some(state.to_string());
            let line = build_header_line_1(&b, 120).0;
            let badge = line
                .spans
                .iter()
                .find(|s| s.content.contains("PR #42"))
                .unwrap_or_else(|| panic!("{state}: {}", line_text(&line)));
            assert_eq!(badge.content, format!("PR #42 {state}"));
            assert_eq!(badge.style.fg, Some(color), "{state}");
            assert!(line.width() <= 120);
        }

        // Narrow: the badge is dropped before stage/turns are.
        b.pr_state = Some("open".into());
        let without_pr_w = {
            let mut nb = b.clone();
            nb.pr_number = None;
            build_header_line_1(&nb, 200).0.width()
        };
        let narrow = build_header_line_1(&b, without_pr_w).0;
        let text = line_text(&narrow);
        assert!(!text.contains("PR #42"), "{text}");
        assert!(text.contains("coding") && text.contains("turns"), "{text}");
        for w in [52, 30, 20] {
            let l = build_header_line_1(&b, w).0;
            assert!(l.width() <= w, "{w}: {}", line_text(&l));
        }
    }

    #[test]
    fn build_header_pr_badge_url_only_link_renders_fallback() {
        let mut b = sample_build("feat", "active", "coding", None, None, "none");
        b.pr_url = Some("https://forge.example/reviews/abc-def".into());
        b.pr_state = Some("open".into());
        let line = build_header_line_1(&b, 120).0;
        let badge = line
            .spans
            .iter()
            .find(|s| s.content.starts_with("PR"))
            .unwrap_or_else(|| panic!("{}", line_text(&line)));
        assert_eq!(badge.content, "PR open");
        assert_eq!(badge.style.fg, Some(Color::Green));
        // No URL and no number: no badge.
        b.pr_url = None;
        assert!(!line_text(&build_header_line_1(&b, 120).0).contains("PR"));
    }

    #[test]
    fn build_header_fits_52_columns_and_avoids_redundant_dirty_and_false_stale() {
        // 1. Stale + failing + dirty at 52 columns (80x24 Feed view inner width)
        let b_fail = sample_build(
            "t-104-sqlite-wal-checkpoint",
            "blocked",
            "coding",
            Some("aaaaaaa1111111"),
            Some("bbbbbbb2222222"),
            "failed",
        );
        let fail_receipt = LoadedVerifyReceipt {
            receipt: VerifyReceipt {
                id: "vfy_abcdef123456".to_string(),
                build_id: b_fail.id.clone(),
                commit_sha: "bbbbbbb2222222".to_string(),
                tree_sha: "ccccccc3333333".to_string(),
                clean: false,
                passed: false,
                commands: vec![
                    CommandResultRecord {
                        cmd: "cargo fmt --check".to_string(),
                        exit_code: 0,
                        duration_ms: 120,
                    },
                    CommandResultRecord {
                        cmd: "cargo test".to_string(),
                        exit_code: 1,
                        duration_ms: 3450,
                    },
                ],
                log_path: "verify/vfy_abcdef123456.log".to_string(),
                created_at: "2026-01-01T12:00:00Z".to_string(),
            },
            log_lines: Vec::new(),
            log_truncated: false,
            log_error: None,
        };
        let hdr = build_feed_header_lines(&b_fail, Some(&fail_receipt), 52);
        assert_eq!(hdr.len(), 3);
        assert!(hdr[0].width() <= 52, "line 1 width {}", hdr[0].width());
        assert!(hdr[1].width() <= 52, "line 2 width {}", hdr[1].width());
        let l1: String = hdr[0].spans.iter().map(|s| s.content.as_ref()).collect();
        let l2: String = hdr[1].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(l1.contains("coding") && l1.contains("BLOCKED") && l1.contains("9/25"));
        assert!(
            l2.contains("failed")
                && l2.contains("bbbbbbb")
                && l2.contains("(stale)")
                && l2.contains("FAIL")
                && l2.contains("dirty")
                && l2.contains("1/2"),
            "line 2 missing expected tokens: {l2}"
        );

        // 2. Dirty passing receipt must NOT emit redundant "DIRTY · dirty",
        //    and missing head_sha must NOT emit "(stale)".
        let b_dirty = sample_build(
            "t-200-dirty",
            "active",
            "coding",
            None,
            Some("ddddddd4444444"),
            "dirty",
        );
        let dirty_receipt = LoadedVerifyReceipt {
            receipt: VerifyReceipt {
                id: "vfy_dirty1234567".to_string(),
                build_id: b_dirty.id.clone(),
                commit_sha: "ddddddd4444444".to_string(),
                tree_sha: "eeeeeee5555555".to_string(),
                clean: false,
                passed: true,
                commands: vec![CommandResultRecord {
                    cmd: "cargo test".to_string(),
                    exit_code: 0,
                    duration_ms: 500,
                }],
                log_path: "verify/vfy_dirty.log".to_string(),
                created_at: "2026-01-01T12:00:00Z".to_string(),
            },
            log_lines: Vec::new(),
            log_truncated: false,
            log_error: None,
        };
        let hdr_dirty = build_feed_header_lines(&b_dirty, Some(&dirty_receipt), 85);
        let l2_dirty: String = hdr_dirty[1]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(l2_dirty.contains("DIRTY"), "expected DIRTY in: {l2_dirty}");
        assert!(
            !l2_dirty.contains("DIRTY · dirty"),
            "redundant DIRTY · dirty in: {l2_dirty}"
        );
        assert!(
            !l2_dirty.contains("(stale)"),
            "(stale) must not appear when head_sha is None: {l2_dirty}"
        );
    }

    fn render_app_buffer(app: &App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let _ = render(frame, app);
            })
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn buffer_to_string(buf: &ratatui::buffer::Buffer) -> String {
        let area = buf.area;
        let mut lines = Vec::with_capacity(area.height as usize);
        for y in 0..area.height {
            let mut row = String::with_capacity(area.width as usize);
            for x in 0..area.width {
                if let Some(cell) = buf.cell((x, y)) {
                    row.push_str(cell.symbol());
                }
            }
            lines.push(row.trim_end().to_string());
        }
        lines.join("\n")
    }

    fn find_substring_pos(buf: &ratatui::buffer::Buffer, needle: &str) -> Option<(u16, u16)> {
        let area = buf.area;
        for y in 0..area.height {
            let mut row = String::with_capacity(area.width as usize);
            let mut col_starts: Vec<usize> = Vec::with_capacity(area.width as usize);
            for x in 0..area.width {
                col_starts.push(row.len());
                if let Some(cell) = buf.cell((x, y)) {
                    row.push_str(cell.symbol());
                }
            }
            if let Some(byte_idx) = row.find(needle)
                && let Some(col) = col_starts.iter().position(|&b| b == byte_idx)
            {
                return Some((col as u16, y));
            }
        }
        None
    }

    #[test]
    fn agents_pane_title_omits_window_and_shows_ticket_counts() {
        let mut app = App::new(None);
        app.builds.push(sample_build(
            "t-1-active",
            "active",
            "coding",
            None,
            None,
            "none",
        ));
        app.builds.push(sample_build(
            "t-2-merged",
            "merged",
            "merging",
            None,
            None,
            "passed",
        ));

        let base = buffer_to_string(&render_app_buffer(&app, 120, 30));
        assert!(
            base.contains("┌ Agents "),
            "missing clean Agents title:\n{base}"
        );
        assert!(base.contains("  CHANNEL "), "missing CHANNEL head:\n{base}");
        assert!(!base.contains(" BUILD "), "stale BUILD head:\n{base}");
        assert!(
            !base.contains("Agents ("),
            "unexpected parens in Agents title:\n{base}"
        );
        assert!(
            !base.contains("window:"),
            "unexpected window: in Agents title:\n{base}"
        );
        assert!(
            !base.contains("[*] "),
            "unexpected [*] focus marker:\n{base}"
        );
        assert!(
            base.contains("0 active · 0 queued · 0 triage"),
            "missing right-aligned ticket counts in Agents border:\n{base}"
        );
        assert!(
            !base.contains("t-2-merged"),
            "a finished build never shows:\n{base}"
        );
    }

    fn repo_summary(id: &str, kind: &str, peer: Option<&str>) -> TuiChannelSummary {
        TuiChannelSummary {
            id: id.to_string(),
            kind: kind.to_string(),
            build_id: None,
            pinned_summary: None,
            peer: peer.map(str::to_string),
            archived_at: None,
        }
    }

    /// A non-build turn `start_m`..`end_m` minutes before `now` (`None` end = running).
    fn channel_turn(
        id: &str,
        actor: &str,
        now: DateTime<Utc>,
        start_m: i64,
        end_m: Option<i64>,
    ) -> TurnRun {
        TurnRun {
            id: id.to_string(),
            actor: actor.to_string(),
            runner: "claude".to_string(),
            started_at: (now - ChronoDuration::minutes(start_m)).to_rfc3339(),
            ended_at: end_m.map(|m| (now - ChronoDuration::minutes(m)).to_rfc3339()),
            ..Default::default()
        }
    }

    /// An Agents pane with one 30-minute-old build and channel activity: `#intake` 12m→11m ago,
    /// `#merges` running, `#general` queued with no turns, `#escalations` 40m→38m ago, a chat
    /// turn 3m→2m ago, and `#user-feedback` idle with nothing at all.
    fn channel_activity_app() -> App {
        let now = DateTime::parse_from_rfc3339("2026-01-15T12:00:30Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut app = App::new(None);
        app.set_fixed_now(Some(now));
        let mut b = sample_build("t-1-old", "active", "coding", None, None, "none");
        b.created_at = (now - ChronoDuration::minutes(30)).to_rfc3339();
        app.channels = vec![
            repo_summary("general", "repo", None),
            repo_summary("intake", "repo", None),
            repo_summary("merges", "repo", None),
            repo_summary("escalations", "repo", None),
            repo_summary("user-feedback", "custom", None),
            build_channel("t-1-old", &b),
            repo_summary("dm-claude-1", "dm", Some("claude-1")),
        ];
        app.builds = vec![b];
        app.channel_turns = std::collections::BTreeMap::from([
            (
                "intake".to_string(),
                vec![channel_turn("i", "director", now, 12, Some(11))],
            ),
            (
                "merges".to_string(),
                vec![
                    channel_turn("m0", "feedback", now, 4, Some(3)),
                    channel_turn("m1", "director", now, 1, None),
                ],
            ),
            (
                "escalations".to_string(),
                vec![channel_turn("e", "director", now, 40, Some(38))],
            ),
            (
                "dm-claude-1".to_string(),
                vec![channel_turn("c", "claude-1", now, 3, Some(2))],
            ),
        ]);
        app.queued_channels = std::collections::BTreeSet::from(["general".to_string()]);
        app.chat_agents.insert(
            "claude-1".to_string(),
            ("claude".to_string(), Some("claude-opus-5-5".to_string())),
        );
        app.gantt_window = super::super::app::GanttWindow::Minutes(15);
        app
    }

    /// The `#…`/`@…` labels of the Agents pane's channel rows, top to bottom.
    fn agents_pane_labels(frame: &str) -> Vec<String> {
        frame
            .lines()
            .skip_while(|l| !l.starts_with("┌ Agents"))
            .skip(1)
            .take_while(|l| !l.starts_with('└'))
            .filter_map(|l| l.trim_start_matches('│').split_whitespace().next())
            .filter(|w| w.starts_with('#') || w.starts_with('@'))
            .map(str::to_string)
            .collect()
    }

    /// ADR 029: channel rows follow the ticket rows (repo, custom, then chats) and show only
    /// while running, queued, or overlapping the displayed window; zooming out reveals older
    /// channels and panning moves the window.
    #[test]
    fn agents_channel_rows_follow_the_displayed_window() {
        let mut app = channel_activity_app();
        let frame = buffer_to_string(&render_app_buffer(&app, 160, 40));
        assert_eq!(
            agents_pane_labels(&frame),
            ["#t-1-old", "#general", "#intake", "#merges", "@claude-1"],
            "{frame}"
        );

        // Zooming out to 1h (`↓` twice from 15m) reveals `#escalations`.
        app.zoom_gantt(false);
        app.zoom_gantt(false);
        assert_eq!(
            app.gantt_window,
            super::super::app::GanttWindow::Minutes(60)
        );
        let frame = buffer_to_string(&render_app_buffer(&app, 160, 40));
        assert!(
            agents_pane_labels(&frame).contains(&"#escalations".to_string()),
            "{frame}"
        );

        // A 5m window at NOW hides `#intake` (12m→11m ago); panned back 10m it shows, and the
        // chat (3m→2m ago) leaves.
        app.gantt_window = super::super::app::GanttWindow::Minutes(5);
        let frame = buffer_to_string(&render_app_buffer(&app, 160, 40));
        assert_eq!(
            agents_pane_labels(&frame),
            ["#t-1-old", "#general", "#merges", "@claude-1"],
            "{frame}"
        );
        app.gantt_scroll_offset_secs = 10 * 60;
        let frame = buffer_to_string(&render_app_buffer(&app, 160, 40));
        assert_eq!(
            agents_pane_labels(&frame),
            ["#t-1-old", "#general", "#intake", "#merges"],
            "{frame}"
        );
    }

    /// STATUS is `● <actor>` (Lead-coloured dot, green bold text) for the newest running turn,
    /// cyan bold `QUEUED`, or dim `idle`; below 70 columns a single `●` in the matching tone.
    /// Cards use the Lead colour and are labelled by actor.
    #[test]
    fn agents_channel_status_and_cards_use_the_lead_palette() {
        let app = channel_activity_app();
        let buf = render_app_buffer(&app, 160, 40);
        let frame = buffer_to_string(&buf);
        let row_of = |label: &str| {
            frame
                .lines()
                .find(|l| l.contains(&format!("│  {label} ")))
                .unwrap_or_else(|| panic!("no {label} row:\n{frame}"))
                .to_string()
        };
        assert!(row_of("#merges").contains("● director "), "{frame}");
        assert!(row_of("#merges").contains("▎fee"), "{frame}");
        assert!(row_of("#general").contains("QUEUED"), "{frame}");
        assert!(row_of("#intake").contains(" idle "), "{frame}");
        // A one-minute card is too short for `director`: three letters.
        assert!(row_of("#intake").contains("▎dir "), "{frame}");

        let (_, y) = find_substring_pos(&buf, "│  #merges ").unwrap();
        let (x, _) = (0..buf.area.width)
            .map(|x| (x, y))
            .find(|&(x, y)| buf.cell((x, y)).unwrap().symbol() == "●")
            .unwrap();
        assert_eq!(buf.cell((x, y)).unwrap().fg, Color::LightCyan);
        let text = buf.cell((x + 2, y)).unwrap();
        assert_eq!(text.fg, Color::Green);
        assert!(text.modifier.contains(Modifier::BOLD));
        let (qx, qy) = find_substring_pos(&buf, "QUEUED").unwrap();
        let queued = buf.cell((qx, qy)).unwrap();
        assert_eq!(queued.fg, Color::Cyan);
        assert!(queued.modifier.contains(Modifier::BOLD));
        let (_, iy) = find_substring_pos(&buf, "│  #intake ").unwrap();
        let ix = (0..buf.area.width)
            .find(|&x| {
                (0..4).all(|i| {
                    buf.cell((x + i, iy)).map(|c| c.symbol().to_string())
                        == Some("idle".chars().nth(i as usize).unwrap().to_string())
                })
            })
            .unwrap();
        assert_eq!(buf.cell((ix, iy)).unwrap().fg, Color::DarkGray);
        let (cx, cy) = find_substring_pos(&buf, "▎dir ").unwrap();
        let card = buf.cell((cx + 1, cy)).unwrap();
        assert_eq!(card.fg, Color::LightCyan);
        assert_eq!(card.bg, GanttPhase::Lead.dark_tint());

        // Compact (< 70 columns): one `●` per row in the matching tone.
        let buf = render_app_buffer(&app, 60, 40);
        let narrow = buffer_to_string(&buf);
        for (label, fg) in [
            ("#merges", Color::LightCyan),
            ("#general", Color::Cyan),
            ("#intake", Color::DarkGray),
        ] {
            let (lx, ly) = find_substring_pos(&buf, &format!("│  {label} ")).unwrap();
            let dot = (lx..buf.area.width)
                .find(|&x| buf.cell((x, ly)).unwrap().symbol() == "●")
                .unwrap_or_else(|| panic!("no compact dot on {label}:\n{narrow}"));
            assert_eq!(buf.cell((dot, ly)).unwrap().fg, fg, "{label}");
        }
        assert!(
            !narrow.contains("QUEUED") && !narrow.contains(" idle "),
            "{narrow}"
        );
    }

    /// The Agents pane grows with its rows (channel rows count) up to half the content area,
    /// and its rows scroll with the `↓ N lines` indicator.
    #[test]
    fn agents_pane_height_counts_channel_rows_and_caps_at_half() {
        let app = channel_activity_app();
        let pane_height = |frame: &str| {
            frame
                .lines()
                .skip_while(|l| !l.starts_with("┌ Agents"))
                .take_while(|l| !l.starts_with('└'))
                .count()
                + 1
        };
        // 1 ticket row + 4 channel rows + ruler + borders.
        let frame = buffer_to_string(&render_app_buffer(&app, 160, 50));
        assert_eq!(pane_height(&frame), 8, "{frame}");

        let mut busy = channel_activity_app();
        for i in 0..40 {
            let mut b = sample_build(
                &format!("t-{i}-busy"),
                "active",
                "coding",
                None,
                None,
                "none",
            );
            b.created_at = busy.builds[0].created_at.clone();
            busy.builds.push(b);
        }
        // Content is 50 - header (2) - footer (1) = 47 rows: at most half.
        let frame = buffer_to_string(&render_app_buffer(&busy, 160, 50));
        assert_eq!(pane_height(&frame), 23, "{frame}");
        assert!(
            frame.contains("↓ "),
            "rows below show the indicator:\n{frame}"
        );

        // A short terminal keeps at least 5 rows for the pane and 8 below it.
        let frame = buffer_to_string(&render_app_buffer(&busy, 160, 16));
        assert_eq!(pane_height(&frame), 5, "{frame}");
    }

    /// `◈` toggles are recorded exactly where they are drawn, collapsed (`▸◈`) or not, and a
    /// row whose build has no channel records no row hit.
    #[test]
    fn agents_branch_toggles_match_the_drawn_glyph() {
        let mut app = App::new(None);
        let parent = linked_build("t-10-parent", "active", None);
        let mut child = linked_build("t-11-child", "active", None);
        child.target_branch = parent.branch.clone();
        app.channels = vec![build_channel("t-10-parent", &parent)];
        app.builds = vec![parent, child];
        for collapsed in [false, true] {
            if collapsed {
                app.collapsed_branches.insert("t-10-parent".to_string());
            }
            let backend = TestBackend::new(120, 30);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut hits = HitRegions::default();
            terminal.draw(|frame| hits = render(frame, &app)).unwrap();
            let buf = terminal.backend().buffer().clone();
            assert_eq!(hits.branch_toggles.len(), 1);
            let (rect, slug) = &hits.branch_toggles[0];
            assert_eq!(slug, "t-10-parent");
            let drawn: String = (rect.x..rect.right())
                .map(|x| buf.cell((x, rect.y)).unwrap().symbol().to_string())
                .collect();
            assert_eq!(drawn, if collapsed { "▸◈" } else { "◈" });
            // Only the parent has a channel, so only its row is clickable.
            assert_eq!(hits.agents_rows, vec![(rect.y, "t-10-parent".to_string())]);
        }
    }

    #[test]
    fn general_reply_indicator_is_detached_from_background_director_turns() {
        let mut app = App::new(None);
        app.director_messages = vec![make_message("Hello")];

        // Background Director work without a `#general` reply wake leaves `#general` quiet.
        app.director_active = true;
        app.general_reply_state = ChannelReplyState::Idle;
        let bg = buffer_to_string(&render_app_buffer(&app, 120, 30));
        assert!(!bg.contains("working"), "unexpected working badge:\n{bg}");
        assert!(!bg.contains("idle"), "unexpected idle badge:\n{bg}");
        assert!(!bg.contains("replying"), "unexpected replying line:\n{bg}");

        // Queued `#general` wake shows muted `○ waiting for director…`.
        app.general_reply_state = ChannelReplyState::Queued;
        let queued = buffer_to_string(&render_app_buffer(&app, 120, 30));
        assert!(queued.contains("○ waiting for director…"), "{queued}");

        // Claimed `#general` wake shows inline `● director is replying…` with steady Cyan `director`.
        app.general_reply_state = ChannelReplyState::Replying;
        let buf = render_app_buffer(&app, 120, 30);
        let (x, y) = find_substring_pos(&buf, "● director is replying…").unwrap();
        assert_eq!(buf.cell((x, y)).unwrap().fg, Color::Cyan);
        assert_eq!(buf.cell((x + 2, y)).unwrap().fg, Color::Cyan);
        assert!(
            !buf.cell((x + 2, y))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD)
        );
    }

    fn feeds_channel_app(cid: &str, state: ChannelReplyState) -> App {
        let mut app = App::new(None);
        app.channels_open = true;
        app.selected_feed = FeedLoadTarget::Channel(cid.to_string());
        app.loaded_channel_id = Some(cid.to_string());
        app.loaded_channel_messages = vec![make_message("Hello")];
        app.loaded_channel_reply_state = state;
        app
    }

    /// [`feeds_channel_app`] on `cid` as the channel of build `slug`, linked through
    /// `channels.build_id` (ADR 028): the name alone never makes a build channel.
    fn feeds_build_channel_app(cid: &str, slug: &str, state: ChannelReplyState) -> App {
        let mut app = feeds_channel_app(cid, state);
        let build = sample_build(slug, "active", "coding", None, None, "none");
        app.channels.push(TuiChannelSummary {
            id: cid.to_string(),
            kind: "build".to_string(),
            build_id: Some(build.id.clone()),
            pinned_summary: None,
            peer: None,
            archived_at: None,
        });
        app.builds.push(build);
        app
    }

    #[test]
    fn custom_channel_reply_indicator_renders_loaded_wakes_and_config() {
        use super::super::data::TuiDataLoader;
        use crate::board::Board;
        use crate::config::board_db_path;
        use crate::service::Service;

        let dir = tempfile::TempDir::new().unwrap();
        let config_path = dir.path().join("autobuild.toml");
        std::fs::write(&config_path, "[channels.feedback]\nresponder='director'\n").unwrap();
        let mut board = Board::open_and_init(&board_db_path(dir.path())).unwrap();
        let service = Service::for_repo(dir.path().into(), "user".into(), None).unwrap();
        service
            .msg_post("feedback", "Please review", None, &[])
            .unwrap();
        let mut loader = TuiDataLoader::new(dir.path().into());
        let mut app = feeds_channel_app("feedback", ChannelReplyState::Idle);
        let target = FeedLoadTarget::Channel("feedback".into());
        app.apply_snapshot(loader.load_full(Some(&target)).unwrap());
        let txt = buffer_to_string(&render_app_buffer(&app, 120, 32));
        assert!(txt.contains("○ waiting for director…"), "{txt}");

        let turn = board
            .start_turn_run(None, "director", None, "codex", None, None)
            .unwrap();
        board
            .conn()
            .execute(
                "UPDATE wakes SET status='running', claimed_by_turn_id=?1 WHERE target='director'",
                [&turn.id],
            )
            .unwrap();
        app.apply_snapshot(loader.load_full(Some(&target)).unwrap());
        let txt = buffer_to_string(&render_app_buffer(&app, 120, 32));
        assert!(txt.contains("● director is replying…"), "{txt}");

        // Retained wakes must not render indicators after routing is removed or disabled.
        for config in [
            "[channels.feedback]\n",
            "[channels.feedback]\nresponder='director'\nenabled=false\n",
        ] {
            std::fs::write(&config_path, config).unwrap();
            app.apply_snapshot(loader.load_full(Some(&target)).unwrap());
            let txt = buffer_to_string(&render_app_buffer(&app, 120, 32));
            assert!(!txt.contains("waiting for director"), "{txt}");
            assert!(!txt.contains("director is replying"), "{txt}");
        }
    }

    #[test]
    fn custom_role_responder_reply_indicator_and_live_feed() {
        use super::super::data::TuiDataLoader;
        use crate::board::Board;
        use crate::config::board_db_path;
        use crate::service::Service;

        let dir = tempfile::TempDir::new().unwrap();
        let config_path = dir.path().join("autobuild.toml");
        let active = "[channels.user-feedback]\nresponder='feedback'\n[roles.feedback]\nkind='reactive'\nprompt='Triage'\n";
        std::fs::write(&config_path, active).unwrap();
        let mut board = Board::open_and_init(&board_db_path(dir.path())).unwrap();
        let service = Service::for_repo(dir.path().into(), "user".into(), None).unwrap();
        service
            .msg_post("user-feedback", "It is slow", None, &[])
            .unwrap();
        // An unrelated timer wake for the role keeps the channel quiet on its own.
        board
            .enqueue_wake("feedback", "timer", Some("general"), None)
            .unwrap();
        let mut loader = TuiDataLoader::new(dir.path().into());
        let mut app = feeds_channel_app("user-feedback", ChannelReplyState::Idle);
        let target = FeedLoadTarget::Channel("user-feedback".into());
        app.apply_snapshot(loader.load_full(Some(&target)).unwrap());
        let txt = buffer_to_string(&render_app_buffer(&app, 120, 32));
        assert!(txt.contains("○ waiting for feedback…"), "{txt}");

        let turn = board
            .start_turn_run(None, "feedback", None, "codex", None, None)
            .unwrap();
        board
            .conn()
            .execute(
                "UPDATE wakes SET status='running', claimed_by_turn_id=?1 WHERE target='feedback'",
                [&turn.id],
            )
            .unwrap();
        app.apply_snapshot(loader.load_full(Some(&target)).unwrap());
        let buf = render_app_buffer(&app, 120, 32);
        let (x, y) = find_substring_pos(&buf, "● feedback is replying…")
            .unwrap_or_else(|| panic!("{}", buffer_to_string(&buf)));
        assert_eq!(buf.cell((x + 2, y)).unwrap().fg, Color::Cyan);
        assert!(
            app.visible_agents()
                .iter()
                .any(|(t, running)| t.actor == "feedback" && *running),
            "running reactive role is a live @feedback stream"
        );
        let txt = buffer_to_string(&buf);
        assert!(txt.contains("@feedback"), "{txt}");

        // Disabling the role leaves the channel without an active responder.
        std::fs::write(&config_path, format!("{active}enabled=false\n")).unwrap();
        app.apply_snapshot(loader.load_full(Some(&target)).unwrap());
        let txt = buffer_to_string(&render_app_buffer(&app, 120, 32));
        assert!(!txt.contains("feedback is replying"), "{txt}");
        assert!(!txt.contains("waiting for feedback"), "{txt}");
    }

    #[test]
    fn feeds_build_channel_shows_lead_reply_indicator() {
        let cid = "t-10-reply";
        // New (`<slug>`) and legacy (`build-<slug>`) names resolve through the stored link.
        for ch in [cid, "build-t-10-reply"] {
            let queued = feeds_build_channel_app(ch, cid, ChannelReplyState::Queued);
            let txt = buffer_to_string(&render_app_buffer(&queued, 120, 32));
            assert!(txt.contains("○ waiting for lead…"), "{ch}: {txt}");
        }
        // A build outside `app.builds` (past the finished cap) resolves through the loaded
        // channel's build.
        let mut over_cap = feeds_build_channel_app(cid, cid, ChannelReplyState::Queued);
        over_cap.loaded_channel_build = over_cap.builds.pop();
        let txt = buffer_to_string(&render_app_buffer(&over_cap, 120, 32));
        assert!(txt.contains("○ waiting for lead…"), "{txt}");
        // An unlinked channel has no Lead responder, whatever its name.
        let unlinked = feeds_channel_app("build-t-10-reply", ChannelReplyState::Queued);
        let txt = buffer_to_string(&render_app_buffer(&unlinked, 120, 32));
        assert!(!txt.contains("waiting for lead"), "{txt}");

        let replying = feeds_build_channel_app(cid, cid, ChannelReplyState::Replying);
        let buf = render_app_buffer(&replying, 120, 32);
        let (x, y) = find_substring_pos(&buf, "● lead is replying…")
            .unwrap_or_else(|| panic!("{}", buffer_to_string(&buf)));
        assert_eq!(buf.cell((x + 2, y)).unwrap().symbol(), "l");
        assert_eq!(buf.cell((x + 2, y)).unwrap().fg, Color::Cyan);
        assert!(
            !buf.cell((x + 2, y))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD)
        );

        let idle = feeds_build_channel_app(cid, cid, ChannelReplyState::Idle);
        let txt = buffer_to_string(&render_app_buffer(&idle, 120, 32));
        assert!(!txt.contains("waiting for"), "{txt}");
        assert!(!txt.contains("replying"), "{txt}");
    }

    #[test]
    fn feeds_repo_channels_show_director_reply_indicator() {
        for cid in ["intake", "merges", "general"] {
            let queued = feeds_channel_app(cid, ChannelReplyState::Queued);
            let txt = buffer_to_string(&render_app_buffer(&queued, 120, 32));
            assert!(txt.contains("○ waiting for director…"), "{cid}:\n{txt}");

            let replying = feeds_channel_app(cid, ChannelReplyState::Replying);
            let buf = render_app_buffer(&replying, 120, 32);
            let (x, y) = find_substring_pos(&buf, "● director is replying…")
                .unwrap_or_else(|| panic!("{cid}:\n{}", buffer_to_string(&buf)));
            assert_eq!(buf.cell((x + 2, y)).unwrap().fg, Color::Cyan);
        }
    }

    #[test]
    fn feeds_reply_indicator_hidden_when_stale_or_in_receipt_view() {
        // Loaded snapshot belongs to another channel: no carry-over.
        let mut stale =
            feeds_build_channel_app("t-10-reply", "t-10-reply", ChannelReplyState::Replying);
        stale.selected_feed = FeedLoadTarget::Channel("t-11-other".to_string());
        let txt = buffer_to_string(&render_app_buffer(&stale, 120, 32));
        assert!(!txt.contains("replying"), "{txt}");
        assert!(!txt.contains("waiting for"), "{txt}");

        // Verify Receipt inspector never shows the indicator.
        let mut rcpt =
            feeds_build_channel_app("t-10-reply", "t-10-reply", ChannelReplyState::Replying);
        rcpt.loaded_channel_receipt = Some(LoadedVerifyReceipt {
            receipt: VerifyReceipt {
                id: "vfy_1".to_string(),
                build_id: "bld_t-10-reply".to_string(),
                commit_sha: "1111111".to_string(),
                tree_sha: "2222222".to_string(),
                clean: true,
                passed: true,
                commands: Vec::new(),
                log_path: "verify/vfy_1.log".to_string(),
                created_at: "2026-01-01T12:00:00Z".to_string(),
            },
            log_lines: Vec::new(),
            log_truncated: false,
            log_error: None,
        });
        let txt = buffer_to_string(&render_app_buffer(&rcpt, 120, 32));
        assert!(txt.contains("lead is replying…"), "{txt}");
        rcpt.feed_receipt_view = true;
        let txt = buffer_to_string(&render_app_buffer(&rcpt, 120, 32));
        assert!(txt.contains("[Verify Receipt]"), "{txt}");
        assert!(!txt.contains("replying"), "{txt}");
    }

    #[test]
    fn pulse_rgb_interpolates_along_sine() {
        let pal = PulsePalette::default();
        let peak = Color::Rgb(
            DEFAULT_PULSE_PEAK.0,
            DEFAULT_PULSE_PEAK.1,
            DEFAULT_PULSE_PEAK.2,
        );
        let trough = Color::Rgb(
            DEFAULT_PULSE_TROUGH.0,
            DEFAULT_PULSE_TROUGH.1,
            DEFAULT_PULSE_TROUGH.2,
        );
        let quarter = PULSE_PERIOD / 4;
        let half = PULSE_PERIOD / 2;

        assert_eq!(pulse_rgb(Duration::ZERO, pal), peak);
        assert_eq!(pulse_rgb(half, pal), trough);
        assert_eq!(pulse_rgb(PULSE_PERIOD, pal), peak, "periodic");
        assert_eq!(pulse_rgb(PULSE_PERIOD + half, pal), trough, "periodic");

        let Color::Rgb(r, g, b) = pulse_rgb(quarter, pal) else {
            panic!("expected Rgb");
        };
        for (v, lo, hi) in [
            (r, DEFAULT_PULSE_TROUGH.0, DEFAULT_PULSE_PEAK.0),
            (g, DEFAULT_PULSE_TROUGH.1, DEFAULT_PULSE_PEAK.1),
            (b, DEFAULT_PULSE_TROUGH.2, DEFAULT_PULSE_PEAK.2),
        ] {
            assert!(lo < v && v < hi, "{v} not strictly in ({lo}, {hi})");
        }
        let mid = pulse_rgb(quarter, pal);
        assert!(peak != mid && mid != trough && peak != trough);

        // Monotonically dims from peak to trough over the first half period.
        let mut last_green = u8::MAX;
        for i in 0..=8u32 {
            let t = half * i / 8;
            let Color::Rgb(_, g, _) = pulse_rgb(t, pal) else {
                panic!("expected Rgb");
            };
            assert!(g <= last_green, "green increased at {t:?}");
            last_green = g;
            let (glyph, style) = working_dot(t, true, pal);
            assert_eq!(glyph, "●");
            assert_eq!(style.fg, Some(pulse_rgb(t, pal)));
        }
    }

    #[test]
    fn fallback_indicator_toggles_slowly() {
        let half = (PULSE_PERIOD.as_millis() / 2) as u64;
        for (ms, expected) in [
            (0u64, "●"),
            (half - 1, "●"),
            (half, "◉"),
            (half * 2 - 1, "◉"),
            (half * 2, "●"),
            (half * 3, "◉"),
        ] {
            let (glyph, style) =
                working_dot(Duration::from_millis(ms), false, PulsePalette::default());
            assert_eq!(glyph, expected, "at {ms}ms");
            assert_eq!(style.fg, Some(Color::Cyan));
        }

        let mut app = App::new(None);
        app.general_reply_state = ChannelReplyState::Replying;
        app.anim_elapsed = Duration::from_millis(half);
        let txt = buffer_to_string(&render_app_buffer(&app, 120, 30));
        assert!(txt.contains("◉ director is replying…"), "{txt}");
        app.anim_elapsed = Duration::ZERO;
        let txt = buffer_to_string(&render_app_buffer(&app, 120, 30));
        assert!(txt.contains("● director is replying…"), "{txt}");
    }

    #[test]
    fn truecolor_working_indicator_pulses_only_dot_while_word_stays_steady() {
        let mut app = App::new(None);
        app.general_reply_state = ChannelReplyState::Replying;
        app.truecolor = true;
        let pal = PulsePalette::default();
        let mut seen = Vec::new();
        for elapsed in [Duration::ZERO, PULSE_PERIOD / 4, PULSE_PERIOD / 2] {
            app.anim_elapsed = elapsed;
            let buf = render_app_buffer(&app, 120, 30);
            let (x, y) = find_substring_pos(&buf, "● director is replying…").unwrap();
            let dot_cell = buf.cell((x, y)).unwrap();
            assert_eq!(dot_cell.symbol(), "●");
            assert_eq!(dot_cell.fg, pulse_rgb(elapsed, pal));
            seen.push(dot_cell.fg);
            let word_cell = buf.cell((x + 2, y)).unwrap();
            assert_eq!(word_cell.symbol(), "d");
            assert_eq!(word_cell.fg, Color::Cyan);
        }
        assert_eq!(
            seen[0],
            Color::Rgb(
                DEFAULT_PULSE_PEAK.0,
                DEFAULT_PULSE_PEAK.1,
                DEFAULT_PULSE_PEAK.2
            )
        );
        assert_eq!(
            seen[2],
            Color::Rgb(
                DEFAULT_PULSE_TROUGH.0,
                DEFAULT_PULSE_TROUGH.1,
                DEFAULT_PULSE_TROUGH.2
            )
        );
        assert!(seen[0] != seen[1] && seen[1] != seen[2]);
    }

    #[test]
    fn custom_pulse_palette_drives_truecolor_dot_only() {
        let pal = PulsePalette {
            peak: (30, 100, 200),
            trough: (23, 58, 108),
        };
        assert_eq!(pulse_rgb(Duration::ZERO, pal), Color::Rgb(30, 100, 200));
        assert_eq!(pulse_rgb(PULSE_PERIOD / 2, pal), Color::Rgb(23, 58, 108));

        let mut app = App::new(None);
        app.general_reply_state = ChannelReplyState::Replying;
        app.pulse_palette = pal;
        for (elapsed, expected) in [
            (Duration::ZERO, Color::Rgb(30, 100, 200)),
            (PULSE_PERIOD / 2, Color::Rgb(23, 58, 108)),
        ] {
            app.anim_elapsed = elapsed;
            app.truecolor = true;
            let buf = render_app_buffer(&app, 120, 30);
            let (x, y) = find_substring_pos(&buf, "● director is replying…").unwrap();
            assert_eq!(buf.cell((x, y)).unwrap().fg, expected);
            // `director` stays steady ANSI Cyan regardless of the palette.
            assert_eq!(buf.cell((x + 2, y)).unwrap().fg, Color::Cyan);
        }

        // Non-truecolor terminals ignore the palette: Cyan `●`/`◉` toggle.
        for ms in [0u64, 1500] {
            let (_, style) = working_dot(Duration::from_millis(ms), false, pal);
            assert_eq!(style.fg, Some(Color::Cyan));
        }
        app.truecolor = false;
        app.anim_elapsed = Duration::ZERO;
        let buf = render_app_buffer(&app, 120, 30);
        let (x, y) = find_substring_pos(&buf, "● director is replying…").unwrap();
        assert_eq!(buf.cell((x, y)).unwrap().fg, Color::Cyan);
    }

    #[test]
    fn director_and_input_titles_use_dot_separators_and_no_focus_marker() {
        let mut app = App::new(None);

        // Unified `#general` frame with inner `Pinned` header and no `@director` chrome.
        app.director_last_seen_at = None;
        let idle = buffer_to_string(&render_app_buffer(&app, 120, 30));
        assert!(idle.contains("┌ #general ─"), "unexpected title:\n{idle}");
        assert!(idle.contains("Pinned"), "missing Pinned:\n{idle}");
        assert!(!idle.contains("@director"));
        assert!(!idle.contains("┌ Briefing ─"));
        assert!(!idle.contains("[*] "));

        // With `director_last_seen_at`: shows `Pinned · HH:MM` inside `#general`.
        let ts = "2026-01-01T12:00:00Z";
        app.director_last_seen_at = Some(ts.to_string());
        let expected_hhmm = format_hhmm(ts, Tz::UTC);
        let seen = buffer_to_string(&render_app_buffer(&app, 120, 30));
        assert!(
            seen.contains(&format!("Pinned · {expected_hhmm}")),
            "{seen}"
        );

        // Composer draft tag on the internal divider when unfocused, hidden when focused.
        app.draft_for_mut("general").insert_str("hello channel");
        app.focus = FocusPane::Builds;
        let draft = buffer_to_string(&render_app_buffer(&app, 120, 30));
        assert!(draft.contains("├─ draft ─"), "missing draft tag:\n{draft}");
        assert!(!draft.contains("[*] "));

        app.focus = FocusPane::DirectorInput;
        let focused_input = buffer_to_string(&render_app_buffer(&app, 120, 30));
        assert!(!focused_input.contains("├─ draft ─"), "{focused_input}");
        assert!(!focused_input.contains("[*] "));
    }

    #[test]
    fn focus_changes_omit_star_prefix_preserve_alignment_and_keep_cyan_bold_style() {
        use super::super::data::TuiChannelSummary;
        use crate::board::TurnRun;

        let mut app = App::new(None);
        app.builds.push(sample_build(
            "t-10-focus",
            "active",
            "coding",
            Some("1111111"),
            Some("1111111"),
            "passed",
        ));
        app.channels = vec![
            TuiChannelSummary {
                id: "general".to_string(),
                kind: "repo".to_string(),
                build_id: None,
                pinned_summary: None,
                peer: None,
                archived_at: None,
            },
            TuiChannelSummary {
                id: "t-10-focus".to_string(),
                kind: "build".to_string(),
                build_id: Some("bld_t-10-focus".to_string()),
                pinned_summary: None,
                peer: None,
                archived_at: None,
            },
        ];

        // Dashboard: capture baseline coordinates with focus on Builds.
        app.focus = FocusPane::Builds;
        let buf_builds = render_app_buffer(&app, 120, 32);
        let builds_pos = find_substring_pos(&buf_builds, " Agents ").unwrap();
        let general_pos = find_substring_pos(&buf_builds, "┌ #general ").unwrap();
        let dash_tab_pos = find_substring_pos(&buf_builds, " Dashboard ").unwrap();
        let channels_tab_pos = find_substring_pos(&buf_builds, " Channels ").unwrap();

        // Focused Builds title cell is Cyan + BOLD; unfocused `#general` is Gray + not BOLD.
        let builds_cell = buf_builds.cell((builds_pos.0 + 1, builds_pos.1)).unwrap();
        assert_eq!(builds_cell.fg, Color::Cyan);
        assert!(builds_cell.modifier.contains(Modifier::BOLD));
        let general_cell = buf_builds.cell((general_pos.0 + 2, general_pos.1)).unwrap();
        assert_eq!(general_cell.fg, Color::Gray);
        assert!(!general_cell.modifier.contains(Modifier::BOLD));

        // Zero layout shift across Builds focus, `#general` focus, and top-level Tabs focus.
        for (tabs_focused, focus) in [
            (false, FocusPane::Builds),
            (false, FocusPane::DirectorInput),
            (true, FocusPane::Builds),
            (true, FocusPane::DirectorInput),
        ] {
            app.tabs_focused = tabs_focused;
            app.focus = focus;
            let buf = render_app_buffer(&app, 120, 32);
            let txt = buffer_to_string(&buf);
            assert!(
                !txt.contains("[*] "),
                "unexpected [*] marker for ({tabs_focused}, {focus:?}):\n{txt}"
            );
            assert_eq!(find_substring_pos(&buf, " Agents "), Some(builds_pos));
            assert_eq!(find_substring_pos(&buf, "┌ #general "), Some(general_pos));
            assert_eq!(find_substring_pos(&buf, " Dashboard "), Some(dash_tab_pos));
            assert_eq!(
                find_substring_pos(&buf, " Channels "),
                Some(channels_tab_pos)
            );
        }

        // Focused `#general` gets Cyan + BOLD styling while Builds reverts to Gray.
        app.tabs_focused = false;
        app.focus = FocusPane::DirectorInput;
        let buf_general = render_app_buffer(&app, 120, 32);
        let focused_gen_cell = buf_general
            .cell((general_pos.0 + 2, general_pos.1))
            .unwrap();
        assert_eq!(focused_gen_cell.fg, Color::Cyan);
        assert!(focused_gen_cell.modifier.contains(Modifier::BOLD));

        // Focused Tabs bar highlights active `Dashboard` as inverted Cyan pill while dimming panes.
        app.tabs_focused = true;
        let buf_tabs = render_app_buffer(&app, 120, 32);
        let tab_cell = buf_tabs.cell((dash_tab_pos.0 + 1, dash_tab_pos.1)).unwrap();
        assert_eq!(tab_cell.bg, Color::Cyan);
        assert_eq!(tab_cell.fg, Color::Black);
        assert_eq!(
            buf_tabs
                .cell((general_pos.0 + 2, general_pos.1))
                .unwrap()
                .fg,
            Color::Gray
        );
        app.tabs_focused = false;

        // Channels tab: plain `Channels` sidebar title, channel view, receipt view, running/done/missing agent.
        app.channels_open = true;
        app.selected_feed = FeedLoadTarget::Channel("t-10-focus".to_string());
        app.loaded_channel_id = Some("t-10-focus".to_string());
        app.loaded_channel_receipt = Some(LoadedVerifyReceipt {
            receipt: VerifyReceipt {
                id: "vfy_1".to_string(),
                build_id: "bld_t-10-focus".to_string(),
                commit_sha: "1111111".to_string(),
                tree_sha: "2222222".to_string(),
                clean: true,
                passed: true,
                commands: Vec::new(),
                log_path: "verify/vfy_1.log".to_string(),
                created_at: "2026-01-01T12:00:00Z".to_string(),
            },
            log_lines: Vec::new(),
            log_truncated: false,
            log_error: None,
        });

        app.channels_focus = ChannelsFocus::List;
        let buf_list = render_app_buffer(&app, 120, 32);
        let channels_pos = find_substring_pos(&buf_list, "┌ Channels ─").unwrap();
        let ch_pos = find_substring_pos(&buf_list, " #t-10-focus ").unwrap();
        assert!(!buffer_to_string(&buf_list).contains("[*] "));

        app.channels_focus = ChannelsFocus::View;
        let buf_view = render_app_buffer(&app, 120, 32);
        assert!(!buffer_to_string(&buf_view).contains("[*] "));
        assert_eq!(
            find_substring_pos(&buf_view, "┌ Channels ─"),
            Some(channels_pos)
        );
        assert_eq!(find_substring_pos(&buf_view, " #t-10-focus "), Some(ch_pos));
        let view_title_cell = buf_view.cell((ch_pos.0 + 1, ch_pos.1)).unwrap();
        assert_eq!(view_title_cell.fg, Color::Cyan);
        assert!(view_title_cell.modifier.contains(Modifier::BOLD));

        // Receipt title
        app.feed_receipt_view = true;
        let txt_rcpt = buffer_to_string(&render_app_buffer(&app, 120, 32));
        assert!(txt_rcpt.contains(" #t-10-focus [Verify Receipt] "));
        assert!(!txt_rcpt.contains("[*] "));

        // Running agent, done agent, and missing agent
        app.feed_receipt_view = false;
        app.selected_feed = FeedLoadTarget::Agent("turn_1".to_string());
        app.loaded_agent_turn = Some(TurnRun {
            id: "turn_1".to_string(),
            actor: "coder:t-10-focus".to_string(),
            build_id: Some("bld_t-10-focus".to_string()),
            runner: "codex".to_string(),
            model: Some("gpt-5".to_string()),
            started_at: "2026-01-01T12:00:00Z".to_string(),
            ended_at: None,
            duration_ms: None,
            exit_code: None,
            transcript_path: Some("/tmp/turn_1.log".to_string()),
            input_tokens: None,
            output_tokens: None,
            cached_tokens: None,
            total_tokens: None,
            ..Default::default()
        });
        let txt_running = buffer_to_string(&render_app_buffer(&app, 120, 32));
        assert!(txt_running.contains(" @coder:t-10-focus [RUNNING · "));
        assert!(!txt_running.contains("[*] "));

        app.loaded_agent_turn.as_mut().unwrap().ended_at = Some("2026-01-01T12:00:10Z".to_string());
        app.loaded_agent_turn.as_mut().unwrap().duration_ms = Some(10_000);
        let txt_done = buffer_to_string(&render_app_buffer(&app, 120, 32));
        assert!(txt_done.contains(" @coder:t-10-focus [DONE · 10.0s · parsed] "));
        assert!(!txt_done.contains("[*] "));

        app.loaded_agent_turn = None;
        let txt_missing = buffer_to_string(&render_app_buffer(&app, 120, 32));
        assert!(txt_missing.contains(" @agent (turn_1) "));
        assert!(!txt_missing.contains("[*] "));
    }

    /// The parsed `@agent` view wraps text, summarizes edits, correlates tool results by
    /// `call_id`, hides per-step usage, and shows live tokens while the turn runs.
    #[test]
    fn agent_view_renders_compact_tools_correlated_results_and_live_tokens() {
        use crate::stream::TurnStreamEvent;
        let mut app = App::new(None);
        app.channels_open = true;
        app.selected_feed = FeedLoadTarget::Agent("turn_s".to_string());
        let long = "The tailer keeps partial lines buffered until a terminator arrives, so every \
                    poll returns whole events and the window never splits a record in half.";
        let events = vec![
            TurnStreamEvent::Text {
                text: long.to_string(),
                delta: true,
            },
            TurnStreamEvent::Usage {
                usage: crate::board::TurnUsage {
                    total_tokens: Some(9),
                    ..Default::default()
                },
                final_total: false,
                message_id: None,
            },
            TurnStreamEvent::ToolCall {
                name: "Read".to_string(),
                call_id: Some("toolu_1".to_string()),
                input: Some(serde_json::json!({"file_path": "src/a.rs"})),
                summary: None,
            },
            TurnStreamEvent::ToolResult {
                name: None,
                call_id: Some("toolu_1".to_string()),
                output: Some("fn a() {}".to_string()),
                exit_code: None,
                is_error: false,
                duration_ms: None,
            },
            TurnStreamEvent::ToolCall {
                name: "Edit".to_string(),
                call_id: Some("toolu_2".to_string()),
                input: Some(serde_json::json!({
                    "file_path": "src/a.rs",
                    "old_string": "fn a() {}",
                    "new_string": "fn a() -> u8 {\n    1\n}"
                })),
                summary: None,
            },
        ];
        let turn = TurnRun {
            id: "turn_s".to_string(),
            actor: "coder:t-1".to_string(),
            runner: "claude".to_string(),
            started_at: "2026-01-01T12:00:00Z".to_string(),
            ..Default::default()
        };
        app.apply_agent_stream(
            Some(turn),
            events,
            Vec::new(),
            crate::tui::data::AgentStreamPos::default(),
        );
        app.loaded_agent_live_tokens = Some(4321);
        let txt = buffer_to_string(&render_app_buffer(&app, 120, 32));
        assert!(txt.contains("tokens: 4321"), "{txt}");
        assert!(txt.contains("The tailer keeps partial lines"), "{txt}");
        assert!(txt.contains("record in half."), "{txt}");
        assert!(txt.contains("✓ Read  src/a.rs"), "{txt}");
        assert!(txt.contains("● Edit  src/a.rs"), "{txt}");
        assert!(!txt.contains("fn a()"), "{txt}");
        assert!(!txt.contains("[usage]"), "{txt}");

        // A recorded total wins over the live one; a finished turn never shows live tokens.
        app.loaded_agent_turn.as_mut().unwrap().total_tokens = Some(5000);
        let txt = buffer_to_string(&render_app_buffer(&app, 120, 32));
        assert!(txt.contains("tokens: 5000"), "{txt}");
        let turn = app.loaded_agent_turn.as_mut().unwrap();
        turn.total_tokens = None;
        turn.ended_at = Some("2026-01-01T12:00:10Z".to_string());
        let txt = buffer_to_string(&render_app_buffer(&app, 120, 32));
        assert!(!txt.contains("tokens:"), "{txt}");
    }

    #[test]
    fn header_gap_is_shared_by_all_tabs_when_height_permits() {
        for (tab, _) in HEADER_TABS {
            let mut app = App::new(None);
            app.tickets_open = tab == ScreenTab::Tickets;
            app.channels_open = tab == ScreenTab::Channels;
            for height in [8, 9, 32] {
                let text = buffer_to_string(&render_app_buffer(&app, 100, height));
                let mut rows = text.lines();
                assert!(rows.next().unwrap().starts_with("Autobuild"));
                if height > 8 {
                    assert!(rows.next().unwrap().trim().is_empty(), "{tab:?}\n{text}");
                }
                assert!(!rows.next().unwrap().trim().is_empty(), "{tab:?}\n{text}");
            }
        }
    }

    #[test]
    fn render_header_excludes_icebox_tickets_from_pipeline_counts() {
        let mut app = App::new(None);
        let mk_ticket = |id: &str, status: &str| crate::board::Ticket {
            id: id.to_string(),
            title: format!("Ticket {id}"),
            body: String::new(),
            status: status.to_string(),
            target_branch: "main-v2".to_string(),
            labels: Vec::new(),
            priority: "normal".to_string(),
            assignees: Vec::new(),
            blocked_by: Vec::new(),
            blockers_resolved: true,
            unresolved_blockers: Vec::new(),
            kind: "work".to_string(),
            parent_id: None,
            external_url: None,
            source: "local".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        app.tickets = vec![
            mk_ticket("T-1", "in_progress"),
            mk_ticket("T-2", "ready"),
            mk_ticket("T-3", "ready"),
            mk_ticket("T-4", "triage"),
            mk_ticket("T-5", "icebox"),
            mk_ticket("T-6", "icebox"),
            mk_ticket("T-7", "done"),
            mk_ticket("T-8", "closed"),
        ];
        let txt = buffer_to_string(&render_app_buffer(&app, 120, 24));
        let builds_top = txt.lines().nth(2).unwrap_or("");
        assert!(
            builds_top.contains("1 active · 2 queued · 1 triage"),
            "expected Builds top border to exclude icebox/done/closed, got: {builds_top:?}"
        );
    }

    fn mk_ticket(id: &str, title: &str) -> crate::board::Ticket {
        crate::board::Ticket {
            id: id.to_string(),
            title: title.to_string(),
            body: String::new(),
            status: "in_progress".to_string(),
            target_branch: "main-v2".to_string(),
            labels: Vec::new(),
            priority: "normal".to_string(),
            assignees: Vec::new(),
            blocked_by: Vec::new(),
            blockers_resolved: true,
            unresolved_blockers: Vec::new(),
            kind: "work".to_string(),
            parent_id: None,
            external_url: None,
            source: "local".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    fn linked_build(slug: &str, status: &str, ticket_id: Option<&str>) -> Build {
        let mut b = sample_build(slug, status, "coding", None, None, "none");
        b.ticket_id = ticket_id.map(str::to_string);
        b
    }

    #[test]
    fn fit_build_label_respects_budget_for_ascii_and_unicode() {
        // Full fit keeps the ID and title separated by one space.
        assert_eq!(
            fit_build_label(Some("T-31"), "Add dark mode", 20),
            ("T-31".to_string(), " Add dark mode".to_string())
        );
        // Long titles truncate with an ellipsis after the ID.
        assert_eq!(
            fit_build_label(Some("#42"), "Fix login redirect loop", 12),
            ("#42".to_string(), " Fix log…".to_string())
        );
        // Room for exactly one title cell.
        assert_eq!(
            fit_build_label(Some("T-31"), "Add dark mode", 6),
            ("T-31".to_string(), " …".to_string())
        );
        // Budget too small for ID + separator + one cell degrades to ID only.
        assert_eq!(
            fit_build_label(Some("ENG-123"), "Auth refactor", 8),
            ("ENG-123".to_string(), String::new())
        );
        assert_eq!(
            fit_build_label(Some("ENG-123"), "Auth refactor", 5),
            ("ENG-…".to_string(), String::new())
        );
        // Unlinked builds render the (truncated) text alone.
        assert_eq!(
            fit_build_label(None, "t-7-some-slug", 20),
            (String::new(), "t-7-some-slug".to_string())
        );
        assert_eq!(
            fit_build_label(None, "t-7-some-slug", 6),
            (String::new(), "t-7-s…".to_string())
        );

        let cases: [(Option<&str>, &str); 4] = [
            (Some("ENG-123"), "日本語のタイトル🚀 emoji"),
            (
                Some("#42"),
                "A very long ASCII ticket title that never seems to end",
            ),
            (None, "日本語のスラッグ-🚀"),
            (Some("T-1"), "x"),
        ];
        for (tid, text) in cases {
            for budget in 1..=40 {
                let (id, rest) = fit_build_label(tid, text, budget);
                let used = display_width(&id) + display_width(&rest);
                assert!(
                    used <= budget,
                    "label {id:?}+{rest:?} uses {used} > budget {budget}"
                );
            }
        }
    }

    /// Asserts every visible build row's STATUS text starts exactly under the `STATUS` header
    /// and the Gantt bar starts exactly under the ruler's first label.
    fn assert_build_rows_aligned(buf: &ratatui::buffer::Buffer, row_labels: &[&str]) {
        let frame = buffer_to_string(buf);
        let (status_x, header_y) =
            find_substring_pos(buf, "STATUS").unwrap_or_else(|| panic!("no STATUS:\n{frame}"));
        // The ruler's first label (`-<window>`) on the header row, whatever the window.
        let ruler_x = (status_x + "STATUS".len() as u16..buf.area.width)
            .find(|&x| buf.cell((x, header_y)).unwrap().symbol() == "-")
            .unwrap_or_else(|| panic!("no ruler:\n{frame}"));
        // status_w (11) + one separator space.
        assert_eq!(ruler_x, status_x + 12, "ruler misaligned:\n{frame}");
        for label in row_labels {
            let (_, y) = find_substring_pos(buf, label)
                .unwrap_or_else(|| panic!("missing row {label:?}:\n{frame}"));
            let sym = |x: u16| buf.cell((x, y)).unwrap().symbol().to_string();
            assert_eq!(
                sym(status_x - 1),
                " ",
                "label overflows into STATUS on row {label:?}:\n{frame}"
            );
            assert_ne!(
                sym(status_x),
                " ",
                "STATUS not at header x on row {label:?}:\n{frame}"
            );
            assert_eq!(
                sym(ruler_x - 1),
                " ",
                "STATUS overflows into the bar on row {label:?}:\n{frame}"
            );
            assert_ne!(
                sym(ruler_x),
                " ",
                "Gantt bar not at ruler x on row {label:?}:\n{frame}"
            );
        }
    }

    fn build_channel(id: &str, build: &Build) -> TuiChannelSummary {
        TuiChannelSummary {
            id: id.to_string(),
            kind: "build".to_string(),
            build_id: Some(build.id.clone()),
            pinned_summary: None,
            peer: None,
            archived_at: None,
        }
    }

    /// ADR 029 / ADR 028: ticket rows are labelled by their build channel's id from the
    /// channel record (`#<slug>`, legacy `#build-<slug>`), never by a name prefix, and by
    /// `#<slug>` while no channel is loaded. No caret, no ticket title.
    #[test]
    fn agents_ticket_rows_are_labelled_by_their_channel_record() {
        let mut app = App::new(None);
        app.tickets = vec![
            mk_ticket("T-31", "Add dark mode"),
            mk_ticket("#42", "Fix login redirect"),
        ];
        let new = linked_build("t-31-dark", "active", Some("T-31"));
        let legacy = linked_build("gh-42-login", "active", Some("#42"));
        let unloaded = linked_build("adhoc-fix", "active", None);
        app.channels = vec![
            build_channel("t-31-dark", &new),
            build_channel("build-gh-42-login", &legacy),
        ];
        app.builds = vec![new, legacy, unloaded];
        app.focus = FocusPane::Builds;

        let buf = render_app_buffer(&app, 120, 30);
        let frame = buffer_to_string(&buf);
        for label in ["#t-31-dark", "#build-gh-42-login", "#adhoc-fix"] {
            assert!(frame.contains(label), "missing {label:?}:\n{frame}");
        }
        for title in ["Add dark mode", "Fix login redirect", "#build-adhoc-fix"] {
            assert!(!frame.contains(title), "unexpected {title:?}:\n{frame}");
        }
        assert!(!frame.contains('▸'), "no selection caret:\n{frame}");

        // Labels start right under `CHANNEL`, White on no background.
        let (head_x, _) = find_substring_pos(&buf, "CHANNEL ").unwrap();
        let (x, y) = find_substring_pos(&buf, "#t-31-dark").unwrap();
        assert_eq!(x, head_x);
        let cell = buf.cell((x, y)).unwrap();
        assert_eq!(cell.fg, Color::White);
        assert_eq!(cell.bg, Color::Reset);

        assert_build_rows_aligned(&buf, &["#t-31-dark", "#build-gh-42-login", "#adhoc-fix"]);
    }

    #[test]
    fn builds_column_truncation_preserves_status_and_gantt_alignment() {
        let mut app = App::new(None);
        app.tickets = vec![
            mk_ticket(
                "T-10",
                "Integration branch for the enormous observability overhaul",
            ),
            mk_ticket("ENG-123", "日本語のタイトル🚀 emoji と長い説明文"),
            mk_ticket(
                "#42",
                "An extremely long ASCII ticket title that will never fit the column",
            ),
        ];
        let parent = linked_build("t-10-parent", "active", Some("T-10"));
        let mut cjk = linked_build("eng-123-cjk", "active", Some("ENG-123"));
        cjk.target_branch = parent.branch.clone();
        let mut ascii = linked_build("gh-42-ascii", "active", Some("#42"));
        ascii.target_branch = parent.branch.clone();
        app.builds.push(parent);
        app.builds.push(cjk);
        app.builds.push(ascii);
        app.builds.push(linked_build(
            "standalone-unlinked-build-slug-that-never-fits-the-column",
            "active",
            None,
        ));
        app.builds.push(linked_build(
            "t-77-ticket-row-missing",
            "active",
            Some("T-77"),
        ));

        let rows = [
            "#t-10-parent",
            "#eng-123-cjk",
            "#gh-42-ascii",
            "#standalone",
            "#t-77",
        ];
        for (w, h) in [(80u16, 24u16), (120, 30), (160, 40)] {
            let buf = render_app_buffer(&app, w, h);
            let frame = buffer_to_string(&buf);
            for needle in ["◈", "(0/2)", "├─", "└─", "…"] {
                assert!(
                    frame.contains(needle),
                    "{w}x{h}: missing {needle:?}:\n{frame}"
                );
            }
            assert_build_rows_aligned(&buf, &rows);
        }
    }

    #[test]
    fn gantt_cards_ignore_overlapping_lead_turns_and_protect_labels() {
        use crate::board::TurnRun;

        let now = Utc::now();
        let mut app = App::new(None);
        let mut build = linked_build("t-41-overlap", "active", Some("T-41"));
        build.created_at = (now - ChronoDuration::minutes(20)).to_rfc3339();
        let bid = build.id.clone();
        app.builds.push(build);
        app.tickets = vec![mk_ticket("T-41", "Overlap regression test")];

        let mk_turn = |id: &str, actor: &str, start_m: i64, end_m: Option<i64>| TurnRun {
            id: id.to_string(),
            actor: actor.to_string(),
            build_id: Some(bid.clone()),
            runner: "claude".to_string(),
            model: None,
            started_at: (now - ChronoDuration::minutes(start_m)).to_rfc3339(),
            ended_at: end_m.map(|m| (now - ChronoDuration::minutes(m)).to_rfc3339()),
            duration_ms: None,
            exit_code: Some(0),
            transcript_path: None,
            input_tokens: None,
            output_tokens: None,
            cached_tokens: None,
            total_tokens: None,
            override_scope: None,
            ..Default::default()
        };

        // Real-world pattern: short `lead:` heartbeats overlapping the start & middle of
        // `planner` and `coder`, plus a left-clipped `coder` turn older than the 15m window.
        app.gantt_window = super::super::app::GanttWindow::Minutes(15);
        app.build_turn_runs.insert(
            bid.clone(),
            vec![
                mk_turn("t1", "coder:t-41-overlap", 20, Some(10)),
                mk_turn("t2", "lead:t-41-overlap", 14, Some(13)), // overlaps left-clipped coder
                mk_turn("t3", "planner:t-41-overlap", 9, Some(5)),
                mk_turn("t4", "lead:t-41-overlap", 8, Some(8)), // overlaps `plan` label
                mk_turn("t5", "coder:t-41-overlap", 4, None),
                mk_turn("t6", "lead:t-41-overlap", 3, Some(3)), // overlaps `code` label
            ],
        );

        let frame = buffer_to_string(&render_app_buffer(&app, 140, 20));
        let row = frame
            .lines()
            .find(|l| l.contains("#t-41-overlap"))
            .unwrap_or_else(|| panic!("missing T-41 row:\n{frame}"));
        assert!(row.contains("◀ code"), "left-clipped label mangled:\n{row}");
        assert!(row.contains("▎plan"), "plan label mangled by lead:\n{row}");
        assert!(row.contains("▎code"), "code label mangled by lead:\n{row}");
        assert!(!row.contains("|lan") && !row.contains("c▎de"), "{row}");
    }

    // ---------------------------------------------------------------------
    // T-52: lockstep Gantt timeline (epoch-anchored integer column grid)
    // ---------------------------------------------------------------------

    type GCell = (char, Option<Color>, Option<Color>);

    /// Pure-integer mirror of the production grid, used to build exact test instants.
    #[derive(Clone, Copy, Debug)]
    struct TestGrid {
        window_secs: i64,
        bar_w: usize,
    }

    const GANTT_GRIDS: [TestGrid; 3] = [
        TestGrid {
            window_secs: 600,
            bar_w: 60,
        },
        TestGrid {
            window_secs: 900,
            bar_w: 73,
        },
        TestGrid {
            window_secs: 3600,
            bar_w: 97,
        },
    ];

    fn g_ceil_div(a: i128, b: i128) -> i128 {
        -((-a).div_euclid(b))
    }

    fn g_at(ms: i128) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(ms as i64).expect("valid ms")
    }

    fn g_ts(ms: i128) -> String {
        g_at(ms).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    impl TestGrid {
        fn w(self) -> i128 {
            self.bar_w as i128
        }

        fn window_ms(self) -> i128 {
            i128::from(self.window_secs) * 1000
        }

        fn abs_col(self, ms: i128) -> i128 {
            (ms * self.w()).div_euclid(self.window_ms())
        }

        /// First representable millisecond of absolute column `k`.
        fn col_start(self, k: i128) -> i128 {
            let ms = g_ceil_div(k * self.window_ms(), self.w());
            assert_eq!(self.abs_col(ms), k, "{self:?} col_start({k})");
            assert_eq!(self.abs_col(ms - 1), k - 1, "{self:?} col_start({k})-1");
            ms
        }

        /// Last representable millisecond of absolute column `k`.
        fn col_last(self, k: i128) -> i128 {
            let ms = self.col_start(k + 1) - 1;
            assert_eq!(self.abs_col(ms), k);
            ms
        }

        fn col_mid(self, k: i128) -> i128 {
            self.frac(k, 50)
        }

        /// Instant `pct`% of the way through absolute column `k`.
        fn frac(self, k: i128, pct: i128) -> i128 {
            let s = self.col_start(k);
            let ms = s + pct * (self.col_start(k + 1) - s) / 100;
            assert_eq!(self.abs_col(ms), k, "{self:?} frac({k}, {pct})");
            ms
        }

        /// Timestamp `pct`% into absolute column `k`.
        fn ts_in(self, k: i128, pct: i128) -> String {
            g_ts(self.frac(k, pct))
        }

        /// Absolute column containing 2026-01-01T00:00:00Z.
        fn k0(self) -> i128 {
            let base = parse_rfc3339_utc("2026-01-01T00:00:00Z").unwrap();
            self.abs_col(i128::from(base.timestamp_millis()))
        }

        /// Timestamp `pct`% into the column `j` columns left of K0.
        fn back(self, j: i128, pct: i128) -> String {
            g_ts(self.frac(self.k0() - j, pct))
        }
    }

    fn g_turn(
        id: &str,
        actor: &str,
        build_id: &str,
        start: String,
        end: Option<String>,
    ) -> crate::board::TurnRun {
        crate::board::TurnRun {
            id: id.to_string(),
            actor: actor.to_string(),
            build_id: Some(build_id.to_string()),
            runner: "claude".to_string(),
            model: None,
            started_at: start,
            ended_at: end,
            duration_ms: None,
            exit_code: None,
            transcript_path: None,
            input_tokens: None,
            output_tokens: None,
            cached_tokens: None,
            total_tokens: None,
            override_scope: None,
            ..Default::default()
        }
    }

    fn g_row(build: &Build, integration: bool, landed: Vec<String>) -> BuildTreeRow<'_> {
        BuildTreeRow {
            build,
            depth: 0,
            is_last_sibling: true,
            ancestor_has_more: Vec::new(),
            is_integration_branch: integration,
            collapsed: false,
            landed_children: 0,
            total_children: 0,
            landed_timestamps: landed,
        }
    }

    struct GanttFixture {
        app: App,
        /// (build, is_integration, landed timestamps)
        rows: Vec<(Build, bool, Vec<String>)>,
    }

    const ROW_ALPHA: usize = 0; // active, idle (no active turn): 3 completed cards + `╌` tail
    const ROW_BRAVO: usize = 1; // active: 2 completed cards + live (in-flight) coder card
    const ROW_CHARLIE: usize = 2; // blocked: 2 completed cards + `╍ blocked ╍` tail
    const ROW_DELTA: usize = 3; // integration branch: yellow `─` + `◆` diamonds
    const ROW_ECHO: usize = 4; // active: live card whose `ended_at` is unparseable

    /// Builds whose endpoints sit at deliberately different sub-column fractions, all
    /// `bar_w/4 ..= bar_w-12` columns left of K0 so asserted extents stay clear of clipping
    /// and the `◀`/`▶` marker cells for several column shifts and a whole-column pan.
    fn gantt_fixture(g: TestGrid) -> GanttFixture {
        let w = g.w();
        let q = w / 4;
        let mut app = App::new(None);
        let mut rows = Vec::new();

        let mut alpha = sample_build("alpha", "active", "coding", None, None, "none");
        alpha.created_at = g.back(w - 12, 10);
        app.build_turn_runs.insert(
            alpha.id.clone(),
            vec![
                g_turn(
                    "a1",
                    "planner:alpha",
                    &alpha.id,
                    g.back(w - 13, 37),
                    Some(g.back(w - 20, 62)),
                ),
                g_turn(
                    "a2",
                    "plan-reviewer:alpha",
                    &alpha.id,
                    g.back(w - 23, 90),
                    Some(g.back(w - 30, 10)),
                ),
                g_turn(
                    "a3",
                    "coder:alpha",
                    &alpha.id,
                    g.back(w - 33, 62),
                    Some(g.back(q + 1, 37)),
                ),
            ],
        );
        rows.push((alpha, false, Vec::new()));

        let mut bravo = sample_build("bravo", "active", "coding", None, None, "none");
        bravo.created_at = g.back(w - 14, 50);
        let live = g_turn("b3", "coder:bravo", &bravo.id, g.back(q, 37), None);
        app.active_turn_runs.push(live.clone());
        app.build_turn_runs.insert(
            bravo.id.clone(),
            vec![
                g_turn(
                    "b1",
                    "tester:bravo",
                    &bravo.id,
                    g.back(w - 16, 37),
                    Some(g.back(w - 25, 90)),
                ),
                g_turn(
                    "b2",
                    "code-reviewer:bravo",
                    &bravo.id,
                    g.back(w - 28, 10),
                    Some(g.back(q + 3, 62)),
                ),
                live,
            ],
        );
        rows.push((bravo, false, Vec::new()));

        let mut charlie = sample_build("charlie", "blocked", "coding", None, None, "none");
        charlie.created_at = g.back(w - 15, 90);
        app.build_turn_runs.insert(
            charlie.id.clone(),
            vec![
                g_turn(
                    "c1",
                    "planner:charlie",
                    &charlie.id,
                    g.back(w - 18, 62),
                    Some(g.back(w - 24, 37)),
                ),
                g_turn(
                    "c2",
                    "coder:charlie",
                    &charlie.id,
                    g.back(w - 27, 10),
                    Some(g.back(q + 2, 90)),
                ),
            ],
        );
        rows.push((charlie, false, Vec::new()));

        let mut delta = sample_build("delta", "active", "integrating", None, None, "none");
        delta.created_at = g.back(w - 12, 62);
        rows.push((delta, true, vec![g.back(w - 20, 37), g.back(q + 4, 10)]));

        let mut echo = sample_build("echo", "active", "review", None, None, "none");
        echo.created_at = g.back(w - 19, 25);
        let garbage = g_turn(
            "e1",
            "code-reviewer:echo",
            &echo.id,
            g.back(q + 5, 37),
            Some("not-a-timestamp".to_string()),
        );
        app.active_turn_runs.push(garbage.clone());
        app.build_turn_runs.insert(echo.id.clone(), vec![garbage]);
        rows.push((echo, false, Vec::new()));

        GanttFixture { app, rows }
    }

    fn gantt_cells(spans: &[Span<'static>]) -> Vec<GCell> {
        spans
            .iter()
            .flat_map(|s| {
                s.content
                    .chars()
                    .map(move |ch| (ch, s.style.fg, s.style.bg))
            })
            .collect()
    }

    fn render_fixture(
        fx: &GanttFixture,
        g: TestGrid,
        offset_secs: i64,
        now_ms: i128,
    ) -> Vec<Vec<GCell>> {
        fx.rows
            .iter()
            .map(|(b, integration, landed)| {
                let row = g_row(b, *integration, landed.clone());
                let spans = render_gantt_bar_spans(
                    &fx.app,
                    &row,
                    g.bar_w,
                    g.window_secs,
                    offset_secs,
                    g_at(now_ms),
                    None,
                );
                let cells = gantt_cells(&spans);
                assert_eq!(cells.len(), g.bar_w);
                cells
            })
            .collect()
    }

    /// Maximal runs of cells sharing the same card tint: `(c0, c1_exclusive, tint)`.
    fn card_extents(cells: &[GCell]) -> Vec<(usize, usize, Color)> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < cells.len() {
            if let Some(bg) = cells[i].2 {
                let start = i;
                while i < cells.len() && cells[i].2 == Some(bg) {
                    i += 1;
                }
                out.push((start, i, bg));
            } else {
                i += 1;
            }
        }
        out
    }

    fn diamond_cols(cells: &[GCell]) -> Vec<usize> {
        cells
            .iter()
            .enumerate()
            .filter(|(_, c)| c.0 == '◆')
            .map(|(i, _)| i)
            .collect()
    }

    /// Completed (non-live) card extents per row: everything except cards reaching the
    /// right-edge cell (live cards end at `bar_w`, or under the `▶` marker when panned).
    fn completed_extents(frame: &[Vec<GCell>], bar_w: usize) -> Vec<Vec<(usize, usize, Color)>> {
        frame
            .iter()
            .map(|cells| {
                card_extents(cells)
                    .into_iter()
                    .filter(|&(_, c1, _)| c1 + 1 < bar_w)
                    .collect()
            })
            .collect()
    }

    fn shifted(
        extents: &[Vec<(usize, usize, Color)>],
        by: isize,
    ) -> Vec<Vec<(usize, usize, Color)>> {
        extents
            .iter()
            .map(|row| {
                row.iter()
                    .map(|&(a, b, c)| ((a as isize + by) as usize, (b as isize + by) as usize, c))
                    .collect()
            })
            .collect()
    }

    fn frame_debug(frame: &[Vec<GCell>]) -> String {
        frame
            .iter()
            .map(|r| r.iter().map(|c| c.0).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Every `now` sample inside absolute column `k`: first ms, +1, every 250 ms, mid, last ms.
    fn samples_within_column(g: TestGrid, k: i128) -> Vec<i128> {
        let start = g.col_start(k);
        let last = g.col_last(k);
        let mut out = vec![start, start + 1, g.col_mid(k), last];
        let mut t = start;
        while t <= last {
            out.push(t);
            t += 250;
        }
        out
    }

    #[test]
    fn gantt_completed_segments_invariant_within_column() {
        for g in GANTT_GRIDS {
            let fx = gantt_fixture(g);
            let k0 = g.k0();
            for offset_secs in [0, 60] {
                let base = render_fixture(&fx, g, offset_secs, g.col_start(k0));
                // Sanity: the fixture really has the cards we expect to be checking.
                let ext = completed_extents(&base, g.bar_w);
                assert_eq!(ext[ROW_ALPHA].len(), 3, "{g:?}\n{}", frame_debug(&base));
                assert_eq!(ext[ROW_BRAVO].len(), 2, "{g:?}\n{}", frame_debug(&base));
                assert_eq!(ext[ROW_CHARLIE].len(), 2, "{g:?}\n{}", frame_debug(&base));
                assert_eq!(
                    diamond_cols(&base[ROW_DELTA]).len(),
                    2,
                    "{g:?}\n{}",
                    frame_debug(&base)
                );
                for now_ms in samples_within_column(g, k0) {
                    let frame = render_fixture(&fx, g, offset_secs, now_ms);
                    assert!(
                        frame == base,
                        "{g:?} offset={offset_secs}s now={}: frame changed within one column\nnow0:\n{}\nnow:\n{}",
                        g_ts(now_ms),
                        frame_debug(&base),
                        frame_debug(&frame)
                    );
                }
                // Boundary sanity: crossing into the next column does change the frame.
                let next = render_fixture(&fx, g, offset_secs, g.col_start(k0 + 1));
                assert_ne!(
                    next, base,
                    "{g:?} offset={offset_secs}s: next column identical"
                );
            }
        }
    }

    #[test]
    fn gantt_completed_segments_shift_in_lockstep_per_column() {
        for g in GANTT_GRIDS {
            let fx = gantt_fixture(g);
            let k0 = g.k0();
            for offset_secs in [0, 60] {
                let base = render_fixture(&fx, g, offset_secs, g.col_start(k0));
                let base_ext = completed_extents(&base, g.bar_w);
                let base_diamonds = diamond_cols(&base[ROW_DELTA]);
                for n in 1..=5i128 {
                    let k = k0 + n;
                    let samples = [
                        (g.col_start(k) - 1, n - 1),
                        (g.col_start(k), n),
                        (g.col_start(k) + 1, n),
                        (g.col_mid(k), n),
                        (g.col_last(k), n),
                    ];
                    for (now_ms, shift) in samples {
                        let frame = render_fixture(&fx, g, offset_secs, now_ms);
                        let by = -(shift as isize);
                        assert_eq!(
                            completed_extents(&frame, g.bar_w),
                            shifted(&base_ext, by),
                            "{g:?} offset={offset_secs}s now={} (expect shift {shift})\nnow0:\n{}\nnow:\n{}",
                            g_ts(now_ms),
                            frame_debug(&base),
                            frame_debug(&frame)
                        );
                        let expect_d: Vec<usize> = base_diamonds
                            .iter()
                            .map(|&c| (c as isize + by) as usize)
                            .collect();
                        assert_eq!(
                            diamond_cols(&frame[ROW_DELTA]),
                            expect_d,
                            "{g:?} offset={offset_secs}s now={} diamonds",
                            g_ts(now_ms)
                        );
                    }
                }
            }
        }
    }

    /// Representative `now` samples at offset 0: within K0 plus before/at/after each of the
    /// next five column boundaries.
    fn lockstep_samples(g: TestGrid) -> Vec<i128> {
        let k0 = g.k0();
        let mut out = samples_within_column(g, k0);
        for n in 1..=5 {
            let k = k0 + n;
            out.extend([
                g.col_start(k) - 1,
                g.col_start(k),
                g.col_start(k) + 1,
                g.col_mid(k),
                g.col_last(k),
            ]);
        }
        out
    }

    fn render_one(
        app: &App,
        build: &Build,
        integration: bool,
        landed: Vec<String>,
        g: TestGrid,
        offset_secs: i64,
        now_ms: i128,
    ) -> Vec<GCell> {
        let row = g_row(build, integration, landed);
        let spans = render_gantt_bar_spans(
            app,
            &row,
            g.bar_w,
            g.window_secs,
            offset_secs,
            g_at(now_ms),
            None,
        );
        gantt_cells(&spans)
    }

    fn row_debug(cells: &[GCell]) -> String {
        cells.iter().map(|c| c.0).collect()
    }

    #[test]
    fn gantt_live_segments_flush_with_now() {
        for g in GANTT_GRIDS {
            let fx = gantt_fixture(g);
            let last = g.bar_w - 1;
            for now_ms in lockstep_samples(g) {
                let axis = GanttAxis::new(g_at(now_ms), g.window_secs, 0, g.bar_w);
                assert_eq!(axis.live_end(), g.w());
                assert_eq!(axis.col(g_at(now_ms)), g.w() - 1, "NOW is the last cell");

                let frame = render_fixture(&fx, g, 0, now_ms);
                let ctx = format!("{g:?} now={}\n{}", g_ts(now_ms), frame_debug(&frame));

                // In-flight turn (`ended_at: None`) ends at exclusive `bar_w`.
                let code = GanttPhase::Code.dark_tint();
                let bravo = card_extents(&frame[ROW_BRAVO]);
                assert_eq!(
                    bravo.last().map(|e| (e.1, e.2)),
                    Some((g.bar_w, code)),
                    "{ctx}"
                );
                assert_eq!(frame[ROW_BRAVO][last].2, Some(code), "{ctx}");

                // Unparseable `ended_at` is treated as live too.
                let review = GanttPhase::Review.dark_tint();
                let echo = card_extents(&frame[ROW_ECHO]);
                assert_eq!(
                    echo.last().map(|e| (e.1, e.2)),
                    Some((g.bar_w, review)),
                    "{ctx}"
                );

                // Blocked tail runs through the NOW cell, starting right after the last card.
                let charlie = card_extents(&frame[ROW_CHARLIE]);
                let tail_from = charlie.last().unwrap().1;
                assert_eq!(frame[ROW_CHARLIE][tail_from].0, '╍', "{ctx}");
                assert_eq!(
                    (frame[ROW_CHARLIE][last].0, frame[ROW_CHARLIE][last].1),
                    ('╍', Some(Color::Red)),
                    "{ctx}"
                );
                assert!(
                    row_debug(&frame[ROW_CHARLIE]).contains("╍ blocked ╍"),
                    "{ctx}"
                );

                // Idle active build's `╌` tail also reaches the NOW cell.
                assert_eq!(frame[ROW_ALPHA][last].0, '╌', "{ctx}");

                // Live integration track reaches the NOW cell.
                assert_eq!(
                    (frame[ROW_DELTA][last].0, frame[ROW_DELTA][last].1),
                    ('─', Some(Color::Yellow)),
                    "{ctx}"
                );

                // No right-overflow marker on any unpanned live row.
                assert!(frame.iter().all(|r| r[last].0 != '▶'), "{ctx}");
            }
        }
    }

    #[test]
    fn gantt_pan_offset_is_whole_columns_and_lockstep() {
        // Half-up rounding of the pan offset to whole columns.
        let at0 = g_at(GANTT_GRIDS[0].col_start(GANTT_GRIDS[0].k0()));
        let cols = |window: i64, offset: i64, bar_w: usize| {
            GanttAxis::new(at0, window, offset, bar_w).offset_cols
        };
        assert_eq!(cols(600, 0, 60), 0);
        assert_eq!(cols(600, 60, 60), 6);
        assert_eq!(cols(600, 14, 60), 1); // 1.4 cols
        assert_eq!(cols(600, 15, 60), 2); // 1.5 cols, half up
        assert_eq!(cols(900, 60, 73), 5); // 4.87 cols
        assert_eq!(cols(3600, 60, 97), 2); // 1.62 cols

        let g = GANTT_GRIDS[0];
        let fx = gantt_fixture(g);
        let last = g.bar_w - 1;
        let unpanned = render_fixture(&fx, g, 0, g.col_start(g.k0()));
        let unpanned_ext = completed_extents(&unpanned, g.bar_w);
        let unpanned_d = diamond_cols(&unpanned[ROW_DELTA]);
        for now_ms in lockstep_samples(g) {
            let shift = (g.abs_col(now_ms) - g.k0()) as isize;
            let axis = GanttAxis::new(g_at(now_ms), g.window_secs, 60, g.bar_w);
            assert_eq!(axis.live_end(), g.w() + 6);

            let frame = render_fixture(&fx, g, 60, now_ms);
            let ctx = format!("now={}\n{}", g_ts(now_ms), frame_debug(&frame));
            assert_eq!(
                completed_extents(&frame, g.bar_w),
                shifted(&unpanned_ext, 6 - shift),
                "{ctx}"
            );
            let expect_d: Vec<usize> = unpanned_d
                .iter()
                .map(|&c| (c as isize + 6 - shift) as usize)
                .collect();
            assert_eq!(diamond_cols(&frame[ROW_DELTA]), expect_d, "{ctx}");

            // Every live row overflows right; the marker wins over the live card's tint.
            for r in [ROW_ALPHA, ROW_BRAVO, ROW_CHARLIE, ROW_DELTA, ROW_ECHO] {
                assert_eq!(
                    frame[r][last],
                    ('▶', Some(Color::DarkGray), None),
                    "row {r}: {ctx}"
                );
                assert_ne!(frame[r][0].0, '◀', "row {r} starts inside window: {ctx}");
            }
            // The live card runs right up to the marker.
            assert_eq!(
                frame[ROW_BRAVO][last - 1].2,
                Some(GanttPhase::Code.dark_tint()),
                "{ctx}"
            );
        }

        // `◀` appears iff the build started left of the window.
        let mut app = App::new(None);
        let w = g.w();
        let mut old = sample_build("foxtrot", "active", "coding", None, None, "none");
        old.created_at = g.back(w + 10, 37); // beyond the 6-col pan too
        let mut fresh = sample_build("golf", "active", "coding", None, None, "none");
        fresh.created_at = g.back(w - 2, 37);
        let now_ms = g.col_start(g.k0());
        for offset in [0, 60] {
            let a = render_one(&app, &old, false, Vec::new(), g, offset, now_ms);
            assert_eq!(a[0].0, '◀', "{}", row_debug(&a));
            let b = render_one(&app, &fresh, false, Vec::new(), g, offset, now_ms);
            assert_ne!(b[0].0, '◀', "{}", row_debug(&b));
        }
        // A left-clipped turn on a build that started left of the window keeps `◀` too.
        app.build_turn_runs.insert(
            old.id.clone(),
            vec![g_turn(
                "f1",
                "coder:foxtrot",
                &old.id,
                g.back(w + 8, 37),
                Some(g.back(w / 2, 50)),
            )],
        );
        let a = render_one(&app, &old, false, Vec::new(), g, 60, now_ms);
        assert_eq!(a[0].0, '◀', "{}", row_debug(&a));
    }

    #[test]
    fn gantt_axis_columns_and_edge_rules() {
        // `abs_col` around boundaries, including pre-epoch instants (floor semantics).
        for g in GANTT_GRIDS {
            let axis = GanttAxis::new(g_at(g.col_start(g.k0())), g.window_secs, 0, g.bar_w);
            for k in [g.k0() - 1, g.k0(), g.k0() + 1, 1, 0, -1, -2, -g.w() - 3] {
                assert_eq!(axis.abs_col(g_at(g.col_start(k))), k, "{g:?} k={k}");
                assert_eq!(axis.abs_col(g_at(g.col_start(k) - 1)), k - 1, "{g:?} k={k}");
                assert_eq!(axis.abs_col(g_at(g.col_last(k))), k, "{g:?} k={k}");
            }
            assert_eq!(axis.abs_col(g_at(-1)), -1, "{g:?}");
        }

        let g = GANTT_GRIDS[0];
        let w = g.w();
        let k0 = g.k0();
        let last = g.bar_w - 1;
        let plan = GanttPhase::Plan.dark_tint();
        let code = GanttPhase::Code.dark_tint();
        let test = GanttPhase::Test.dark_tint();
        let mut app = App::new(None);

        // Zero-length completed final turn: exactly 1 cell at its floor column, and the tail
        // that follows doesn't overpaint it.
        let mut zero = sample_build("zero", "active", "coding", None, None, "none");
        zero.created_at = g.back(40, 10);
        let t = g.back(30, 37);
        app.build_turn_runs.insert(
            zero.id.clone(),
            vec![g_turn("z1", "planner:zero", &zero.id, t.clone(), Some(t))],
        );
        let cells = render_one(&app, &zero, false, Vec::new(), g, 0, g.col_start(k0));
        assert_eq!(
            card_extents(&cells),
            vec![(last - 30, last - 29, plan)],
            "{}",
            row_debug(&cells)
        );
        assert_eq!(cells[last - 30].0, '▎');
        assert_eq!(cells[last - 29].0, '╌', "{}", row_debug(&cells));
        assert_eq!(cells[last].0, '╌', "{}", row_debug(&cells));

        // A completed turn ending in the NOW column ends at exclusive `bar_w-1`; the tail
        // covers the NOW cell.
        let mut ended = sample_build("ended", "active", "coding", None, None, "none");
        ended.created_at = g.back(20, 10);
        app.build_turn_runs.insert(
            ended.id.clone(),
            vec![g_turn(
                "n1",
                "coder:ended",
                &ended.id,
                g.back(15, 37),
                Some(g.ts_in(k0, 20)),
            )],
        );
        let cells = render_one(&app, &ended, false, Vec::new(), g, 0, g.col_last(k0));
        assert_eq!(
            card_extents(&cells),
            vec![(last - 15, last, code)],
            "{}",
            row_debug(&cells)
        );
        assert_eq!(cells[last].0, '╌', "{}", row_debug(&cells));

        // A live turn that started in the NOW column is a 1-cell card at `bar_w-1`.
        let mut started = sample_build("started", "active", "testing", None, None, "none");
        started.created_at = g.back(20, 10);
        let live = g_turn("s1", "tester:started", &started.id, g.ts_in(k0, 0), None);
        app.active_turn_runs.push(live.clone());
        app.build_turn_runs.insert(started.id.clone(), vec![live]);
        let cells = render_one(&app, &started, false, Vec::new(), g, 0, g.col_last(k0));
        assert_eq!(
            card_extents(&cells),
            vec![(last, g.bar_w, test)],
            "{}",
            row_debug(&cells)
        );

        // Landed diamonds: one at NOW is drawn in the NOW cell; one just before the left edge
        // is dropped, one at the first ms of the left edge lands in column 0.
        let left_col = k0 + 1 - w;
        let mut integ = sample_build("integ", "active", "integrating", None, None, "none");
        integ.created_at = g_ts(g.col_start(left_col));
        let landed = vec![
            g_ts(g.col_start(k0)),
            g_ts(g.col_start(left_col) - 1),
            g_ts(g.col_start(left_col)),
        ];
        let cells = render_one(&app, &integ, true, landed, g, 0, g.col_start(k0));
        assert_eq!(diamond_cols(&cells), vec![0, last], "{}", row_debug(&cells));

        // A card starting left of the window clips to c0 = 0 with no `▎`; `◀` takes cell 0.
        let mut clipped = sample_build("clipped", "active", "coding", None, None, "none");
        clipped.created_at = g.back(w + 5, 10);
        app.build_turn_runs.insert(
            clipped.id.clone(),
            vec![g_turn(
                "k1",
                "coder:clipped",
                &clipped.id,
                g.back(w + 2, 37),
                Some(g.back(20, 62)),
            )],
        );
        let cells = render_one(&app, &clipped, false, Vec::new(), g, 0, g.col_start(k0));
        assert_eq!(cells[0], ('◀', Some(Color::DarkGray), None));
        assert_eq!(
            card_extents(&cells),
            vec![(1, last - 20, code)],
            "{}",
            row_debug(&cells)
        );
        assert!(!row_debug(&cells).contains('▎'), "{}", row_debug(&cells));
        assert!(
            row_debug(&cells).starts_with("◀ code"),
            "{}",
            row_debug(&cells)
        );

        // Merged build with a parseable `updated_at` ends at `col(updated_at)` with no `▶`.
        let mut merged = sample_build("merged", "merged", "merged", None, None, "none");
        merged.created_at = g.back(40, 10);
        merged.updated_at = g.back(20, 50);
        app.build_turn_runs.insert(
            merged.id.clone(),
            vec![g_turn(
                "m1",
                "coder:merged",
                &merged.id,
                g.back(38, 37),
                Some(g.back(22, 62)),
            )],
        );
        let cells = render_one(&app, &merged, false, Vec::new(), g, 0, g.col_start(k0));
        assert_eq!(card_extents(&cells), vec![(last - 38, last - 22, code)]);
        assert_eq!(cells[last - 22].0, '─', "{}", row_debug(&cells));
        assert_eq!(cells[last - 21].0, '─', "{}", row_debug(&cells));
        assert!(
            cells[last - 20..].iter().all(|c| c.0 == ' ' || c.0 == '┆'),
            "{}",
            row_debug(&cells)
        );

        // ... and with an unparseable `updated_at` it is treated as live (reaches NOW).
        merged.updated_at = "garbage".to_string();
        let cells = render_one(&app, &merged, false, Vec::new(), g, 0, g.col_start(k0));
        assert_eq!(cells[last].0, '─', "{}", row_debug(&cells));
        assert!(cells.iter().all(|c| c.0 != '▶'), "{}", row_debug(&cells));

        // A future-dated turn (clock skew) beyond the right edge is not drawn, and doesn't
        // produce a tail past NOW either.
        let mut skew = sample_build("skew", "active", "testing", None, None, "none");
        skew.created_at = g.back(30, 10);
        app.build_turn_runs.insert(
            skew.id.clone(),
            vec![
                g_turn(
                    "x1",
                    "planner:skew",
                    &skew.id,
                    g.back(25, 37),
                    Some(g.back(20, 62)),
                ),
                g_turn("x2", "tester:skew", &skew.id, g.ts_in(k0 + 5, 37), None),
            ],
        );
        let cells = render_one(&app, &skew, false, Vec::new(), g, 0, g.col_start(k0));
        assert_eq!(
            card_extents(&cells),
            vec![(last - 25, last - 20, plan)],
            "{}",
            row_debug(&cells)
        );
        assert!(cells.iter().all(|c| c.0 != '╌'), "{}", row_debug(&cells));

        // Unparseable `created_at` with no turns falls back to `now`: the build starts at
        // `col(now) = bar_w-1` unpanned (its 1-col fallback Code card, which the idle tail
        // must not overpaint), and at `bar_w-1+offset_cols` when panned (off-screen right,
        // so only `▶`).
        let mut nostart = sample_build("nostart", "active", "coding", None, None, "none");
        nostart.created_at = "garbage".to_string();
        let cells = render_one(&app, &nostart, false, Vec::new(), g, 0, g.col_mid(k0));
        assert_eq!(
            card_extents(&cells),
            vec![(last, g.bar_w, code)],
            "{}",
            row_debug(&cells)
        );
        assert_eq!(cells[last].0, '▎', "{}", row_debug(&cells));
        assert!(
            cells[..last].iter().all(|c| c.0 == ' ' || c.0 == '┆'),
            "{}",
            row_debug(&cells)
        );
        let cells = render_one(&app, &nostart, false, Vec::new(), g, 60, g.col_mid(k0));
        assert!(card_extents(&cells).is_empty(), "{}", row_debug(&cells));
        assert_eq!(cells[last].0, '▶', "{}", row_debug(&cells));
    }

    /// T-56: a build with no specialist turns shows a fallback card for its stage across its
    /// whole lifetime; the idle/queued/blocked/waiting tail must start after that card rather
    /// than repaint it. Unmapped stages (no card) keep their tail.
    #[test]
    fn gantt_zero_turn_build_keeps_fallback_stage_card() {
        let forbidden = ['╌', '╍'];
        let forbidden_words = ["queue", "blocked", "blk", "waiting", "wait"];
        for g in GANTT_GRIDS {
            let k0 = g.k0();
            let last = g.bar_w - 1;
            let now_ms = g.col_start(k0);
            let stages = [
                ("planning", GanttPhase::Plan),
                ("plan_review", GanttPhase::Review),
                ("coding", GanttPhase::Code),
                ("testing", GanttPhase::Test),
            ];
            // (status, queued?)
            let states = [
                ("active", false),
                ("active", true),
                ("blocked", false),
                ("ready_to_merge", false),
            ];
            for (stage, phase) in stages {
                for (status, queued) in states {
                    for with_lead_turn in [false, true] {
                        let mut build = sample_build("zt", status, stage, None, None, "none");
                        build.created_at = g.back(20, 10);
                        let mut app = App::new(None);
                        if queued {
                            app.queued_build_ids.insert(build.id.clone());
                        }
                        if with_lead_turn {
                            // A completed `lead:` turn doesn't count as specialist history.
                            app.build_turn_runs.insert(
                                build.id.clone(),
                                vec![g_turn(
                                    "l1",
                                    "lead:zt",
                                    &build.id,
                                    g.back(19, 37),
                                    Some(g.back(18, 62)),
                                )],
                            );
                        }
                        let cells = render_one(&app, &build, false, Vec::new(), g, 0, now_ms);
                        let row = row_debug(&cells);
                        let ctx = format!(
                            "{g:?} stage={stage} status={status} queued={queued} lead={with_lead_turn}\n{row}"
                        );
                        assert_eq!(
                            card_extents(&cells),
                            vec![(last - 20, g.bar_w, phase.dark_tint())],
                            "{ctx}"
                        );
                        assert_eq!(cells[last - 20].0, '▎', "{ctx}");
                        assert!(row.contains(&format!("▎{}", phase.full_label())), "{ctx}");
                        assert!(!row.contains(forbidden), "{ctx}");
                        for word in forbidden_words {
                            assert!(!row.contains(word), "{ctx}");
                        }
                    }
                }
            }

            // Control: an unmapped stage pushes no fallback card, so the blocked rail stays.
            let mut merging = sample_build("zm", "blocked", "merging", None, None, "none");
            merging.created_at = g.back(20, 10);
            let app = App::new(None);
            let cells = render_one(&app, &merging, false, Vec::new(), g, 0, now_ms);
            let row = row_debug(&cells);
            assert!(card_extents(&cells).is_empty(), "{g:?}\n{row}");
            assert!(row.contains("╍ blocked ╍"), "{g:?}\n{row}");
        }
    }

    fn pending_png(name: &str) -> crate::tui::composer::PendingAttachment {
        crate::tui::composer::PendingAttachment {
            display_name: name.to_string(),
            ext: "png",
            bytes: b"\x89PNG\r\n\x1a\n".to_vec(),
        }
    }

    /// Renders the full app and returns the buffer, hit regions, and native cursor position.
    fn render_with_hits(
        app: &App,
        width: u16,
        height: u16,
    ) -> (ratatui::buffer::Buffer, HitRegions, Position) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut hits = HitRegions::default();
        terminal
            .draw(|frame| {
                hits = render(frame, app);
            })
            .unwrap();
        let cursor = terminal.get_cursor_position().unwrap();
        (terminal.backend().buffer().clone(), hits, cursor)
    }

    fn render_input_only(app: &App, area: Rect) -> (String, HitRegions) {
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let mut hits = HitRegions::default();
        let border_style = Style::default().fg(Color::DarkGray);
        terminal
            .draw(|frame| {
                render_inline_general_composer(
                    frame,
                    area,
                    app,
                    &mut hits,
                    area.x,
                    border_style,
                    area.x.saturating_add(area.width.saturating_sub(1)),
                    border_style,
                    0,
                );
            })
            .unwrap();
        (buffer_to_string(terminal.backend().buffer()), hits)
    }

    #[test]
    fn attachment_strip_adds_one_row_and_keeps_cursor_on_text_rows() {
        let mut app = App::new(None);
        app.focus = FocusPane::DirectorInput;
        app.draft_for_mut("general").insert_str("hello");
        let (_, base_hits, _) = render_with_hits(&app, 120, 30);
        let base_h = base_hits.director_input_pane.unwrap().height;
        assert!(base_hits.attachment_remove.is_empty());

        app.draft_for_mut("general")
            .add_attachment(pending_png("image-1.png"))
            .unwrap();
        let (buf, hits, cursor) = render_with_hits(&app, 120, 30);
        let pane = hits.director_input_pane.unwrap();
        assert_eq!(pane.height, base_h + 1, "strip adds exactly one row");
        let strip_y = pane.y + pane.height - 1;

        let (chip_x, chip_y) = find_substring_pos(&buf, "[image-1.png ×]").expect("chip rendered");
        assert_eq!(chip_y, strip_y, "chip sits on the bottom inner row");

        let geom = hits.composer_geometry.as_ref().unwrap();
        assert_eq!(geom.inner_rect.y + geom.inner_rect.height, strip_y);
        assert!(
            cursor.y >= geom.inner_rect.y && cursor.y < strip_y,
            "{cursor:?}"
        );
        assert_eq!(
            find_substring_pos(&buf, "> hello").unwrap().1,
            geom.inner_rect.y
        );

        assert_eq!(hits.attachment_remove.len(), 1);
        let (rect, idx) = hits.attachment_remove[0];
        assert_eq!(idx, 0);
        assert_eq!((rect.y, rect.width, rect.height), (strip_y, 2, 1));
        assert_eq!(rect.x, chip_x + 13);
        assert_eq!(buf.cell((rect.x, rect.y)).unwrap().symbol(), "×");

        // Removing the last attachment collapses the extra row.
        app.draft_for_mut("general").remove_attachment(0);
        let (_, collapsed, _) = render_with_hits(&app, 120, 30);
        assert_eq!(collapsed.director_input_pane.unwrap().height, base_h);
        assert!(collapsed.attachment_remove.is_empty());
    }

    #[test]
    fn attachment_strip_overflows_on_narrow_terminals_and_shows_draft_title() {
        let mut app = App::new(None);
        for i in 1..=4 {
            app.draft_for_mut("general")
                .add_attachment(pending_png(&format!("image-{i}.png")))
                .unwrap();
        }
        app.focus = FocusPane::Builds;
        let (buf, hits, _) = render_with_hits(&app, 40, 40);
        let txt = buffer_to_string(&buf);
        assert!(txt.contains("[image-1.png ×]"), "{txt}");
        assert!(txt.contains("+3 more"), "{txt}");
        assert_eq!(hits.attachment_remove.len(), 1);
        // Image-only draft counts as a draft when unfocused (shown on the composer divider).
        assert!(txt.contains("├─ draft ─"), "{txt}");
    }

    #[test]
    fn short_and_compact_composers_fall_back_to_image_counts() {
        let mut app = App::new(None);
        app.draft_for_mut("general").insert_str("hi");
        app.draft_for_mut("general")
            .add_attachment(pending_png("a.png"))
            .unwrap();
        app.draft_for_mut("general")
            .add_attachment(pending_png("b.png"))
            .unwrap();

        // 2-row inline composer: 1 divider + 1 text row, no room for the strip.
        let (txt, hits) = render_input_only(&app, Rect::new(0, 0, 60, 2));
        assert!(txt.contains("(+2 img)"), "{txt}");
        assert!(hits.attachment_remove.is_empty());
        assert!(txt.contains("> hi"), "{txt}");

        // Compact single-line mode.
        let (txt, _) = render_input_only(&app, Rect::new(0, 0, 60, 1));
        assert!(txt.contains("hi [+2 img]"), "{txt}");

        let mut only_images = App::new(None);
        only_images
            .draft_for_mut("general")
            .add_attachment(pending_png("a.png"))
            .unwrap();
        let (txt, _) = render_input_only(&only_images, Rect::new(0, 0, 60, 1));
        assert!(txt.contains("[+1 img]"), "{txt}");
        assert!(!txt.contains("Type a message"), "{txt}");
    }

    #[test]
    fn transcript_header_shows_image_file_name_and_warn_notice_color() {
        let mut app = App::new(None);
        let mut msg = make_message("see screenshot");
        msg.attachments = vec![crate::board::Attachment {
            kind: "image".to_string(),
            reference: "attachments/img_0123456789abcdef.png".to_string(),
        }];
        app.director_messages = vec![msg];
        let txt = buffer_to_string(&render_app_buffer(&app, 140, 30));
        assert!(txt.contains("[image:img_0123456789abcdef.png]"), "{txt}");

        app.focus = FocusPane::DirectorInput;
        app.status_notice = Some("Clipboard is empty".to_string());
        app.status_notice_warn = true;
        let buf = render_app_buffer(&app, 140, 30);
        let txt = buffer_to_string(&buf);
        assert!(txt.contains("Ctrl-V: paste image"), "{txt}");
        let (x, y) = find_substring_pos(&buf, "Clipboard is empty").unwrap();
        assert_eq!(buf.cell((x, y)).unwrap().fg, Color::Yellow);
        app.status_notice_warn = false;
        let buf = render_app_buffer(&app, 140, 30);
        let (x, y) = find_substring_pos(&buf, "Clipboard is empty").unwrap();
        assert_eq!(buf.cell((x, y)).unwrap().fg, Color::Green);
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn image_att(hex: &str) -> crate::board::Attachment {
        crate::board::Attachment {
            kind: "image".to_string(),
            reference: format!("attachments/img_{hex}.png"),
        }
    }

    fn two_chip_message() -> Message {
        let mut msg = make_message("see screenshots");
        msg.attachments = vec![image_att("0123456789abcdef"), image_att("fedcba9876543210")];
        msg
    }

    fn plain_chip(kind: &str, label: &str) -> HeaderChip {
        HeaderChip {
            kind: kind.to_string(),
            label: label.to_string(),
            target: None,
        }
    }

    #[test]
    fn format_hhmm_uses_the_given_zone_not_the_host() {
        let ts = "2026-01-01T12:00:00Z";
        assert_eq!(format_hhmm(ts, Tz::UTC), "12:00");
        assert_eq!(format_hhmm(ts, Tz::Asia__Kolkata), "17:30");
        assert_eq!(format_hhmm(ts, Tz::America__Toronto), "07:00");
        // DST is resolved per instant.
        assert_eq!(
            format_hhmm("2026-07-01T12:00:00Z", Tz::America__Toronto),
            "08:00"
        );
        assert_eq!(format_hhmm("not a time", Tz::Asia__Kolkata), "--:--");
    }

    #[test]
    fn display_tz_drives_pinned_header_and_chat_timestamps() {
        let mut app = App::new(None);
        app.director_last_seen_at = Some("2026-01-01T12:00:00Z".to_string());
        app.director_messages = vec![make_message("hello")];
        let utc = buffer_to_string(&render_app_buffer(&app, 120, 30));
        assert!(utc.contains("Pinned · 12:00"), "{utc}");
        assert!(utc.contains("12:00 director"), "{utc}");

        app.display_tz = Tz::Asia__Kolkata;
        let ist = buffer_to_string(&render_app_buffer(&app, 120, 30));
        assert!(ist.contains("Pinned · 17:30"), "{ist}");
        assert!(ist.contains("17:30 director"), "{ist}");
        assert!(!ist.contains("12:00 director"), "{ist}");
    }

    #[test]
    fn display_tz_localizes_briefing_and_chat_time_links() {
        let mut app = App::new(None);
        app.set_fixed_now(Some(
            "2026-12-09T18:00:00Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap(),
        ));
        app.director_last_seen_at = Some("2026-01-01T12:00:00Z".to_string());
        app.director_briefing =
            Some("FYI\n- [12-09 16:01Z](time:2026-12-09T16:01Z) held the merge window".to_string());
        app.director_messages = vec![make_message(
            "Defaulting to A at [12-09 16:05Z](time:2026-12-09T16:05Z) unless you say otherwise.",
        )];

        let utc = buffer_to_string(&render_app_buffer(&app, 120, 30));
        assert!(utc.contains("12-09 16:01 held the merge window"), "{utc}");
        assert!(
            utc.contains("Defaulting to A at 12-09 16:05 unless"),
            "{utc}"
        );
        assert!(!utc.contains("(time:") && !utc.contains("16:01Z"), "{utc}");

        app.display_tz = Tz::Asia__Kolkata;
        let ist = buffer_to_string(&render_app_buffer(&app, 120, 30));
        assert!(ist.contains("12-09 21:31 held the merge window"), "{ist}");
        assert!(
            ist.contains("Defaulting to A at 12-09 21:35 unless"),
            "{ist}"
        );
        assert!(!ist.contains("16:01") && !ist.contains("16:05"), "{ist}");

        // Every zone-rendered time is listed explicitly; nothing else may differ.
        let mut expected = utc.clone();
        for (from, to) in [
            ("Pinned · 12:00", "Pinned · 17:30"),
            ("12:00 director", "17:30 director"),
            ("12-09 16:01 held", "12-09 21:31 held"),
            ("A at 12-09 16:05 unless", "A at 12-09 21:35 unless"),
        ] {
            assert_eq!(expected.matches(from).count(), 1, "{from}: {utc}");
            expected = expected.replace(from, to);
        }
        assert_eq!(expected, ist);
    }

    #[test]
    fn header_attachment_chips_wrap_with_body_indent() {
        // "HH:MM director" (14) + " [image:img_….png]" (33) fits 60; the second chip does not.
        let ts = format_hhmm(&two_chip_message().created_at, Tz::UTC);
        let lines = render_message_lines_inner(&[two_chip_message()], 60, false, Tz::UTC).lines;
        assert_eq!(
            line_text(&lines[0]),
            format!("{ts} director [image:img_0123456789abcdef.png]")
        );
        assert_eq!(line_text(&lines[1]), "  [image:img_fedcba9876543210.png]");
        assert_eq!(
            lines[1].spans.last().unwrap().style.fg,
            Some(Color::Cyan),
            "chip keeps its style"
        );
        assert_eq!(line_text(&lines[2]), "  see screenshots");

        // Wide enough: both chips stay on the lead line.
        let lines = render_message_lines_inner(&[two_chip_message()], 120, false, Tz::UTC).lines;
        assert!(line_text(&lines[0]).ends_with("[image:img_fedcba9876543210.png]"));
        assert_eq!(line_text(&lines[1]), "  see screenshots");
    }

    #[test]
    fn reply_header_chips_wrap_with_reply_indent() {
        let mut reply = two_chip_message();
        reply.id = 8;
        reply.thread_id = Some(7);
        let ts = format_hhmm(&reply.created_at, Tz::UTC);
        let lines = render_message_lines_inner(&[reply], 60, true, Tz::UTC).lines;
        assert_eq!(
            line_text(&lines[0]),
            format!("  ↳ {ts} director re #7 [image:img_0123456789abcdef.png]")
        );
        assert_eq!(
            line_text(&lines[1]),
            "      [image:img_fedcba9876543210.png]"
        );
    }

    #[test]
    fn external_agent_author_colors_and_header_spans() {
        assert_eq!(author_color("external:antigravity"), Color::LightMagenta);
        assert_eq!(author_color("external"), Color::LightMagenta);
        assert_eq!(author_color("user"), Color::Yellow);
        assert_eq!(author_color("external:"), Color::White);

        let spans = author_header_spans("external:antigravity");
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].content, "antigravity");
        assert_eq!(spans[0].style.fg, Some(Color::LightMagenta));
        assert!(spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(spans[1].content, " [external]");
        assert_eq!(spans[1].style.fg, Some(Color::LightMagenta));
        assert!(!spans[1].style.add_modifier.contains(Modifier::BOLD));

        assert_eq!(
            spans_text(&author_header_spans("external")),
            "agent [external]"
        );
        // A raw DB suffix that sanitizes to nothing falls back to `agent`.
        assert_eq!(
            spans_text(&author_header_spans("external:\x1b[31m")),
            "agent [external]"
        );
        assert_eq!(
            spans_text(&author_header_spans("external:a\x1b[31mb")),
            "ab [external]"
        );

        let user = author_header_spans("user");
        assert_eq!(user.len(), 1);
        assert_eq!(user[0].content, "user");
        assert_eq!(user[0].style.fg, Some(Color::Yellow));
        assert!(user[0].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn external_agent_header_renders_badge_truncates_and_wraps_chips() {
        let mut msg = make_message("hello from outside");
        msg.author = "external:antigravity".to_string();
        let ts = format_hhmm(&msg.created_at, Tz::UTC);
        let lines =
            render_message_lines_inner(std::slice::from_ref(&msg), 80, false, Tz::UTC).lines;
        assert_eq!(line_text(&lines[0]), format!("{ts} antigravity [external]"));

        // Narrow pane: a single truncated header line within the width.
        let lines =
            render_message_lines_inner(std::slice::from_ref(&msg), 12, false, Tz::UTC).lines;
        let header = line_text(&lines[0]);
        assert!(header.chars().count() <= 12, "{header:?}");
        assert!(header.ends_with('…'), "{header:?}");

        // Chips wrap onto an indented continuation line; the badge stays intact.
        let mut chipped = two_chip_message();
        chipped.author = "external:antigravity".to_string();
        let lines = render_message_lines_inner(&[chipped], 40, false, Tz::UTC).lines;
        assert_eq!(line_text(&lines[0]), format!("{ts} antigravity [external]"));
        assert!(
            line_text(&lines[1]).starts_with("  [image:"),
            "{:?}",
            line_text(&lines[1])
        );
        for line in &lines {
            assert!(
                line_text(line).chars().count() <= 40,
                "{:?}",
                line_text(line)
            );
        }
    }

    #[test]
    fn header_lines_never_exceed_narrow_widths() {
        let mut msg = two_chip_message();
        msg.author = format!("coder:{}", "very-long-build-slug-".repeat(5));
        for width in [0usize, 1, 2, 4, 8, 20] {
            let lines = layout_header_lines(
                vec![
                    Span::raw("12:00 "),
                    Span::styled(msg.author.clone(), Style::default().fg(Color::Blue)),
                ],
                &[
                    plain_chip("image", "img_0123456789abcdef.png"),
                    plain_chip("file", "x"),
                ],
                width,
                6,
            )
            .lines;
            if width == 0 {
                assert!(lines.is_empty());
                continue;
            }
            for line in &lines {
                assert!(
                    line.width() <= width,
                    "width {width}: {:?} is {} wide",
                    line_text(line),
                    line.width()
                );
            }
            // The over-wide lead is ellipsized, keeping its style.
            assert!(line_text(&lines[0]).ends_with('…'), "{:?}", lines[0]);
        }
        let lines = layout_header_lines(
            vec![Span::raw("12:00 "), Span::raw("director")],
            &[plain_chip("image", "img_0123456789abcdef.png")],
            20,
            2,
        )
        .lines;
        assert_eq!(line_text(&lines[0]), "12:00 director");
        assert_eq!(line_text(&lines[1]), "  [image:img_01234…]");
        assert_eq!(fit_chip("image", "abc", 7), "[image…");
        assert_eq!(fit_chip("image", "abc", 9), "[image:…]");
    }

    #[test]
    fn director_pane_never_starts_a_row_with_a_bare_chip() {
        let mut app = App::new(None);
        app.director_messages = vec![two_chip_message()];
        let (buf, hits, _) = render_with_hits(&app, 80, 30);
        let pane = hits.director_chat_pane.expect("director chat pane");
        // Border + 1 col padding.
        let inner_x = pane.x + 2;
        let mut chips = 0;
        for y in pane.y..pane.y + pane.height {
            let row: String = (inner_x..pane.x + pane.width)
                .filter_map(|x| buf.cell((x, y)).map(|c| c.symbol().to_string()))
                .collect();
            assert!(!row.starts_with("[image:"), "row {y}: {row:?}");
            chips += row.matches("[image:").count();
        }
        assert_eq!(chips, 2, "both chips rendered");
    }

    fn footer_row(app: &App, width: u16) -> (ratatui::buffer::Buffer, String) {
        let buf = render_app_buffer(app, width, 40);
        let y = buf.area.height - 1;
        let row: String = (0..width)
            .filter_map(|x| buf.cell((x, y)).map(|c| c.symbol().to_string()))
            .collect();
        (buf, row)
    }

    const COMPOSER_HINTS: &str = "Enter: send  Shift+Enter: newline";

    #[test]
    fn long_warning_notice_replaces_footer_hints() {
        let mut app = App::new(None);
        app.focus = FocusPane::DirectorInput;
        let notice = format!("wl-paste: {}", "x".repeat(140));
        app.status_notice = Some(notice);
        app.status_notice_warn = true;
        let (_, row) = footer_row(&app, 140);
        assert!(!row.contains(COMPOSER_HINTS), "{row:?}");
        assert!(row.starts_with(" wl-paste: xxx"), "{row:?}");
        assert!(row.trim_end().ends_with('…'), "{row:?}");
        assert_eq!(display_width(row.trim_end()), 140, "{row:?}");

        // A short warning still fits next to the hints, unchanged.
        app.status_notice = Some("Clipboard is empty".to_string());
        let (_, row) = footer_row(&app, 140);
        assert!(row.contains(COMPOSER_HINTS), "{row:?}");
        assert!(row.contains(" | Clipboard is empty"), "{row:?}");

        // last_error is a warning too.
        app.status_notice = None;
        app.last_error = Some("e".repeat(200));
        let (_, row) = footer_row(&app, 140);
        assert!(row.starts_with(" err: eee"), "{row:?}");
        assert!(row.trim_end().ends_with('…'), "{row:?}");
    }

    #[test]
    fn long_info_notice_keeps_hints_and_is_ellipsized() {
        let mut app = App::new(None);
        app.focus = FocusPane::DirectorInput;
        app.status_notice = Some(format!("Attached {}", "y".repeat(140)));
        app.status_notice_warn = false;
        let (buf, row) = footer_row(&app, 140);
        assert!(row.starts_with(COMPOSER_HINTS), "{row:?}");
        assert!(row.contains(" | Attached yyy"), "{row:?}");
        let y = buf.area.height - 1;
        assert_eq!(buf.cell((139, y)).unwrap().symbol(), "…", "{row:?}");
    }

    #[test]
    fn narrow_footer_with_long_warning_does_not_panic() {
        let mut app = App::new(None);
        app.focus = FocusPane::DirectorInput;
        app.status_notice = Some("z".repeat(100));
        app.status_notice_warn = true;
        let mut terminal = Terminal::new(TestBackend::new(30, 1)).unwrap();
        terminal
            .draw(|frame| render_footer(frame, Rect::new(0, 0, 30, 1), &app))
            .unwrap();
        let row = buffer_to_string(terminal.backend().buffer());
        assert!(row.ends_with('…'), "{row:?}");
        assert_eq!(display_width(&row), 30, "{row:?}");
    }

    #[test]
    fn issues_tab_renders_sidebar_groups_metadata_strip_and_markdown_body() {
        let mut app = App::new(None);
        app.builds = vec![linked_build("t-4-oauth", "active", Some("T-4"))];

        let mut active_ticket = mk_ticket("T-4", "Implement OAuth token rotation");
        active_ticket.status = "in_progress".to_string();
        active_ticket.priority = "high".to_string();
        active_ticket.labels = vec!["auth".to_string(), "security".to_string()];
        active_ticket.blocked_by = vec!["T-1".to_string()];
        active_ticket.body = "## Context\n\nRotate **refresh tokens** safely.\n\n- [x] Add rotation\n- [ ] Verify revocation\n\n```rust\nlet ok = true;\n```".to_string();

        let mut queued_ticket = mk_ticket("T-14", "Add webhook retry backoff");
        queued_ticket.status = "ready".to_string();

        let mut triage_ticket = mk_ticket("T-15", "Investigate lock contention");
        triage_ticket.status = "triage".to_string();

        app.tickets = vec![active_ticket, queued_ticket, triage_ticket];
        for key in crate::tui::app::parse_key_sequence("2").unwrap() {
            app.handle_key(key);
        }

        let (buf, hits, _) = render_with_hits(&app, 120, 35);
        let txt = buffer_to_string(&buf);

        // Top bar renders all three tabs and hit regions without layout shift on tab focus.
        assert_eq!(hits.tab_regions.len(), 3);
        let unfocused_xs: Vec<u16> = hits.tab_regions.iter().map(|(r, _)| r.x).collect();
        app.tabs_focused = true;
        let (focused_buf, focused_hits, _) = render_with_hits(&app, 120, 35);
        let focused_txt = buffer_to_string(&focused_buf);
        let focused_xs: Vec<u16> = focused_hits.tab_regions.iter().map(|(r, _)| r.x).collect();
        assert_eq!(
            unfocused_xs, focused_xs,
            "tab focus must not cause layout shift"
        );
        assert!(focused_txt.contains("1-3: jump"), "{focused_txt}");
        app.tabs_focused = false;

        // Sidebar groups appear in ACTIVE -> QUEUE -> TRIAGE order.
        let y_active = find_substring_pos(&buf, "ACTIVE")
            .expect("ACTIVE heading")
            .1;
        let y_queue = find_substring_pos(&buf, "QUEUE").expect("QUEUE heading").1;
        let y_triage = find_substring_pos(&buf, "TRIAGE")
            .expect("TRIAGE heading")
            .1;
        assert!(y_active < y_queue && y_queue < y_triage);
        assert_eq!(hits.ticket_rows.len(), 3);

        // Detail pane renders metadata strip, joined divider, and Markdown body (no raw `**`).
        assert!(txt.contains("T-4 Implement OAuth token rotation"), "{txt}");
        assert!(txt.contains("build: coding"), "{txt}");
        assert!(txt.contains("high"), "{txt}");
        assert!(txt.contains("labels: auth, security"), "{txt}");
        assert!(txt.contains("blocked by: T-1"), "{txt}");
        assert!(txt.contains("Rotate refresh tokens safely."), "{txt}");
        assert!(!txt.contains("**refresh tokens**"), "{txt}");
        assert!(txt.contains("let ok = true;"), "{txt}");
        assert!(txt.contains("Tab: pane  Esc: tabs  q: quit"), "{txt}");
    }

    // --- T-74: per-channel Channels drafts and the receipt toggle -----------------------------

    use super::super::data::TuiChannelSummary;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    fn feed_keys(app: &mut App, keys: &str) {
        for key in crate::tui::app::parse_key_sequence(keys).unwrap() {
            app.handle_key(key);
        }
    }

    fn left_click(app: &mut App, pos: (u16, u16), hits: &HitRegions) {
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: pos.0,
                row: pos.1,
                modifiers: KeyModifiers::NONE,
            },
            hits,
        );
    }

    /// Channels open on `#a` (sidebar focused) with `#a` and `#b` listed.
    fn two_channel_feeds_app() -> App {
        let mut app = App::new(None);
        app.builds = ["a", "b"]
            .iter()
            .map(|slug| sample_build(slug, "running", "coding", None, None, "none"))
            .collect();
        app.channels = std::iter::once(("general", "repo", None))
            .chain([("a", "build", Some("bld_a")), ("b", "build", Some("bld_b"))])
            .map(|(id, kind, build_id)| TuiChannelSummary {
                id: id.to_string(),
                kind: kind.to_string(),
                build_id: build_id.map(str::to_string),
                pinned_summary: None,
                peer: None,
                archived_at: None,
            })
            .collect();
        app.channels_open = true;
        app.channels_focus = ChannelsFocus::List;
        app.selected_feed = FeedLoadTarget::Channel("a".to_string());
        app
    }

    fn with_receipt(app: &mut App, cid: &str) {
        app.loaded_channel_id = Some(cid.to_string());
        app.loaded_channel_receipt = Some(LoadedVerifyReceipt {
            receipt: VerifyReceipt {
                id: "vfy_1".to_string(),
                build_id: "bld_a".to_string(),
                commit_sha: "1111111".to_string(),
                tree_sha: "2222222".to_string(),
                clean: true,
                passed: true,
                commands: Vec::new(),
                log_path: "verify/vfy_1.log".to_string(),
                created_at: "2026-01-01T12:00:00Z".to_string(),
            },
            log_lines: Vec::new(),
            log_truncated: false,
            log_error: None,
        });
    }

    fn cells_text(buf: &ratatui::buffer::Buffer, r: Rect) -> String {
        (r.x..r.x + r.width)
            .filter_map(|x| buf.cell((x, r.y)).map(|c| c.symbol().to_string()))
            .collect()
    }

    #[test]
    fn feeds_draft_tag_and_composer_owner_follow_the_selected_channel() {
        let mut app = two_channel_feeds_app();
        feed_keys(&mut app, "i,h,i,Tab");
        assert_eq!(app.channels_focus, ChannelsFocus::List);

        let (buf, hits, _) = render_with_hits(&app, 120, 32);
        let txt = buffer_to_string(&buf);
        assert!(txt.contains("├─ draft ─"), "{txt}");
        assert!(txt.contains("> hi"), "{txt}");
        assert_eq!(hits.composer_owner.as_deref(), Some("a"));

        // `#b` has no draft: no tag, and its own owner.
        feed_keys(&mut app, "j");
        assert_eq!(app.selected_feed, FeedLoadTarget::Channel("b".to_string()));
        let (buf, hits, _) = render_with_hits(&app, 120, 32);
        let txt = buffer_to_string(&buf);
        assert!(!txt.contains("├─ draft ─"), "{txt}");
        assert!(!txt.contains("> hi"), "{txt}");
        assert_eq!(hits.composer_owner.as_deref(), Some("b"));

        // Back on `#a`, the draft (and its tag) are still there.
        feed_keys(&mut app, "k");
        let txt = buffer_to_string(&render_app_buffer(&app, 120, 32));
        assert!(txt.contains("├─ draft ─"), "{txt}");
        assert!(txt.contains("> hi"), "{txt}");

        // Agent selection draws no channel composer.
        app.selected_feed = FeedLoadTarget::Agent("trn_x".to_string());
        let (_, hits, _) = render_with_hits(&app, 120, 32);
        assert_eq!(hits.composer_owner, None);

        // Dashboard composer is owned by `#general`.
        let (_, hits, _) = render_with_hits(&App::new(None), 120, 32);
        assert_eq!(hits.composer_owner.as_deref(), Some("general"));
    }

    #[test]
    fn stale_chip_click_after_sidebar_switch_leaves_new_channel_intact() {
        let mut app = two_channel_feeds_app();
        for (cid, name) in [("a", "a.png"), ("b", "b.png")] {
            app.channel_drafts
                .entry(cid.to_string())
                .or_default()
                .add_attachment(pending_png(name))
                .unwrap();
        }
        let (buf, hits, _) = render_with_hits(&app, 120, 32);
        assert_eq!(hits.attachment_remove.len(), 1);
        let (x_rect, _) = hits.attachment_remove[0];
        assert_eq!(buf.cell((x_rect.x, x_rect.y)).unwrap().symbol(), "×");

        // `j` switches to `#b` before the next render; the old chip click is stale.
        feed_keys(&mut app, "j");
        left_click(&mut app, (x_rect.x, x_rect.y), &hits);
        assert_eq!(app.channel_drafts["b"].attachments().len(), 1);
        assert_eq!(app.channel_drafts["a"].attachments().len(), 1);

        // After a redraw for `#b`, its own chip removes from its own draft.
        let (_, hits, _) = render_with_hits(&app, 120, 32);
        let (x_rect, _) = hits.attachment_remove[0];
        left_click(&mut app, (x_rect.x, x_rect.y), &hits);
        assert!(
            app.channel_drafts
                .get("b")
                .is_none_or(|c| !c.has_attachments())
        );
        assert_eq!(app.channel_drafts["a"].attachments().len(), 1);
    }

    #[test]
    fn receipt_badge_variants_match_rendered_cells_and_toggle_on_click() {
        let mut app = two_channel_feeds_app();
        with_receipt(&mut app, "a");

        let badge_of = |app: &App| {
            let (buf, hits, _) = render_with_hits(app, 120, 32);
            let (r, cid) = hits.receipt_toggle.clone().expect("badge region");
            assert_eq!(cid, "a");
            (cells_text(&buf, r), r, hits)
        };

        // Sidebar focus: `v receipt`.
        let (text, _, _) = badge_of(&app);
        assert_eq!(text, "v receipt");

        // Channel composer focused: `^R receipt`; still the only hint once the feed scrolls.
        app.channels_focus = ChannelsFocus::View;
        assert!(app.is_feed_channel_composer_active());
        let (text, _, _) = badge_of(&app);
        assert_eq!(text, "^R receipt");
        app.loaded_channel_messages = (0..25)
            .map(|i| make_message(&format!("message {i}")))
            .collect();
        let (text, r, hits) = badge_of(&app);
        assert_eq!(text, "^R receipt");
        let (buf, _, _) = render_with_hits(&app, 120, 32);
        let row: String = cells_text(&buf, Rect::new(0, r.y, 120, 1));
        assert!(row.contains(" ^R receipt "), "{row}");
        assert!(!row.contains("PgUp/PgDn"), "{row}");

        // Clicking the badge opens the receipt and keeps the draft untouched.
        feed_keys(&mut app, "w,i,p");
        left_click(&mut app, (r.x + 3, r.y), &hits);
        assert!(app.feed_receipt_view);
        assert_eq!(app.active_feed_composer().text(), "wip");
        let (text, r, hits) = badge_of(&app);
        assert_eq!(text, "v messages");

        // Clicking `v messages` goes back to the composer.
        left_click(&mut app, (r.x, r.y), &hits);
        assert!(!app.feed_receipt_view);
        assert!(app.is_feed_channel_composer_active());
        // Just left of the badge is not the badge.
        let (_, r, hits) = badge_of(&app);
        left_click(&mut app, (r.x - 1, r.y), &hits);
        assert!(!app.feed_receipt_view);
    }

    #[test]
    fn general_frame_omits_pgup_pgdn_hint_but_keeps_scroll_below() {
        let mut app = App::new(None);
        app.tabs_focused = false;
        app.focus = FocusPane::DirectorInput;
        app.director_messages = (0..25)
            .map(|i| make_message(&format!("message number {i}")))
            .collect();
        let briefing: Vec<String> = (0..40).map(|i| format!("- item {i}")).collect();
        app.director_briefing = Some(briefing.join("\n"));

        // Side-by-side (>= SIDE_BY_SIDE_MIN_WIDTH): `↓ N lines` stays on the Pinned bottom border.
        let (buf, hits, _) = render_with_hits(&app, 120, 32);
        let txt = buffer_to_string(&buf);
        assert!(hits.director_chat_max_scroll > 0, "{txt}");
        assert!(hits.briefing_max_scroll > 0, "{txt}");
        assert!(!txt.contains("PgUp/PgDn"), "{txt}");
        let (_, y) = find_substring_pos(&buf, "↓ ").expect("Pinned scroll-below indicator");
        let row = row_text(&buf, y);
        assert!(row.contains(" line"), "{row}");
        assert!(
            row.trim_end().ends_with('┘'),
            "not the bottom border: {row}"
        );

        // Stacked (< SIDE_BY_SIDE_MIN_WIDTH): no hint on the bottom border either.
        let (buf, hits, _) = render_with_hits(&app, 80, 32);
        let txt = buffer_to_string(&buf);
        assert!(hits.director_chat_max_scroll > 0, "{txt}");
        assert!(hits.briefing_max_scroll > 0, "{txt}");
        assert!(!txt.contains("PgUp/PgDn"), "{txt}");
        assert!(txt.contains("↓ "), "{txt}");
    }

    #[test]
    fn channel_frames_omit_pgup_pgdn_hint_and_keep_receipt_badge_clicks() {
        let mut app = two_channel_feeds_app();
        with_receipt(&mut app, "a");
        app.channels_focus = ChannelsFocus::View;
        app.loaded_channel_messages = (0..25)
            .map(|i| make_message(&format!("message {i}")))
            .collect();
        let pinned: Vec<String> = (0..40).map(|i| format!("- pinned item {i}")).collect();
        let pinned = pinned.join("\n");

        // (label, terminal width, pinned summary)
        let cases = [
            ("side-by-side", 120u16, Some(pinned.clone())),
            ("stacked", 80, Some(pinned.clone())),
            ("feed-only", 120, None),
        ];
        for (label, width, pinned_summary) in cases {
            let has_pinned = pinned_summary.is_some();
            app.loaded_channel_pinned_summary = pinned_summary;
            app.feed_pinned_scroll = 0;
            let (buf, hits, _) = render_with_hits(&app, width, 32);
            let txt = buffer_to_string(&buf);
            let view = hits.modal_view.expect("feed view rect");
            match label {
                "side-by-side" => assert!(view.width >= FEED_SIDE_BY_SIDE_MIN_WIDTH, "{label}"),
                "stacked" => assert!(view.width < FEED_SIDE_BY_SIDE_MIN_WIDTH, "{label}"),
                _ => {}
            }
            assert!(hits.modal_view_max_scroll > 0, "{label}:\n{txt}");
            if has_pinned {
                assert!(hits.modal_pinned_max_scroll > 0, "{label}:\n{txt}");
            }
            assert!(!txt.contains("PgUp/PgDn"), "{label}:\n{txt}");

            let (r, cid) = hits.receipt_toggle.clone().expect("badge region");
            assert_eq!(cid, "a", "{label}");
            assert_eq!(cells_text(&buf, r), "^R receipt", "{label}");
            if label == "side-by-side" {
                let row = row_text(&buf, r.y);
                assert!(row.contains("^R receipt · ↓ "), "{label}: {row}");
            }

            left_click(&mut app, (r.x, r.y), &hits);
            assert!(app.feed_receipt_view, "{label}: badge click opens receipt");
            app.feed_receipt_view = false;
            assert!(app.is_feed_channel_composer_active(), "{label}");
        }
    }

    #[test]
    fn receipt_badge_region_only_exists_when_hints_fit() {
        let mut app = two_channel_feeds_app();
        with_receipt(&mut app, "a");
        app.channels_focus = ChannelsFocus::View;
        app.loaded_channel_messages = (0..25)
            .map(|i| make_message(&format!("message {i}")))
            .collect();
        let badge_only = " ^R receipt ";
        let (mut fit, mut clipped) = (false, false);
        for view_w in 8..=60u16 {
            let mut terminal = Terminal::new(TestBackend::new(view_w, 32)).unwrap();
            let mut hits = HitRegions::default();
            terminal
                .draw(|frame| {
                    render_feed_view(frame, Rect::new(0, 0, view_w, 32), &app, &mut hits);
                })
                .unwrap();
            let buf = terminal.backend().buffer().clone();
            let fits = view_w as usize >= display_width(badge_only) + 2;
            match &hits.receipt_toggle {
                Some((r, _)) => {
                    assert!(fits, "badge region at clipped width {view_w}");
                    assert_eq!(cells_text(&buf, *r), "^R receipt", "width {view_w}");
                    fit = true;
                }
                None => {
                    assert!(!fits, "missing badge region at width {view_w}");
                    clipped = true;
                }
            }
        }
        assert!(fit && clipped, "range covers both cases");

        // No receipt: no badge region at all.
        app.loaded_channel_receipt = None;
        let (_, hits, _) = render_with_hits(&app, 120, 32);
        assert!(hits.receipt_toggle.is_none());
    }

    #[test]
    fn feeds_footer_advertises_receipt_keys_only_with_a_receipt() {
        let mut app = two_channel_feeds_app();
        app.channels_focus = ChannelsFocus::View;
        assert!(app.is_feed_channel_composer_active());
        let (_, row) = footer_row(&app, 140);
        assert!(row.contains(COMPOSER_HINTS), "{row:?}");
        assert!(!row.contains("Ctrl-R"), "{row:?}");
        app.channels_focus = ChannelsFocus::List;
        let (_, row) = footer_row(&app, 140);
        assert_eq!(row.trim_end(), "Tab: pane  Esc: tabs  q: quit");

        with_receipt(&mut app, "a");
        let (_, row) = footer_row(&app, 140);
        assert_eq!(row.trim_end(), "Tab: pane  v: receipt  Esc: tabs  q: quit");
        app.channels_focus = ChannelsFocus::View;
        let (_, row) = footer_row(&app, 140);
        assert_eq!(
            row.trim_end(),
            "Enter: send  Shift+Enter: newline  Ctrl-R: receipt  Tab: channels list  Esc: tabs  Ctrl-U: clear"
        );
        app.feed_receipt_view = true;
        let (_, row) = footer_row(&app, 140);
        assert_eq!(row.trim_end(), "Tab: pane  v: messages  Esc: tabs  q: quit");
    }

    // --- T-83: clickable internal ticket links ----------------------------------------------

    /// Text of the cells in a one-row rect, skipping the filler cells after wide graphemes.
    fn rect_text(buf: &ratatui::buffer::Buffer, r: Rect) -> String {
        let mut out = String::new();
        let mut x = r.x;
        while x < r.x + r.width {
            let sym = buf
                .cell((x, r.y))
                .map(|c| c.symbol().to_string())
                .unwrap_or_default();
            let w = display_width(&sym).max(1) as u16;
            out.push_str(&sym);
            x += w;
        }
        out
    }

    /// `(rendered rect text, ticket id)` of every recorded link hit for `owner`.
    fn link_texts(
        buf: &ratatui::buffer::Buffer,
        hits: &HitRegions,
        owner: &LinkOwner,
    ) -> Vec<(String, String)> {
        hits.ticket_links
            .iter()
            .filter(|h| &h.owner == owner)
            .filter_map(|h| match &h.target {
                LinkTarget::Ticket(id) => Some((rect_text(buf, h.rect), id.clone())),
                LinkTarget::Channel(_) => None,
            })
            .collect()
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[derive(Clone, Copy, Debug)]
    enum PinnedSurface {
        Dashboard,
        Channels,
    }

    impl PinnedSurface {
        const ALL: [PinnedSurface; 2] = [PinnedSurface::Dashboard, PinnedSurface::Channels];

        fn owner(self) -> LinkOwner {
            match self {
                PinnedSurface::Dashboard => LinkOwner::Dashboard,
                PinnedSurface::Channels => LinkOwner::Channel("general".to_string()),
            }
        }
    }

    /// Renders only the `#general` Pinned briefing of `surface` into `area` (inner text area
    /// is `area` minus one column on each side).
    fn render_pinned(
        app: &App,
        surface: PinnedSurface,
        area: Rect,
    ) -> (ratatui::buffer::Buffer, HitRegions) {
        let mut terminal =
            Terminal::new(TestBackend::new(area.right() + 1, area.bottom() + 1)).unwrap();
        let mut hits = HitRegions::default();
        terminal
            .draw(|frame| match surface {
                PinnedSurface::Dashboard => {
                    render_general_pinned_content(frame, area, app, &mut hits, false);
                }
                PinnedSurface::Channels => {
                    render_feed_channel_pinned(frame, area, app, &mut hits, true, None);
                }
            })
            .unwrap();
        (terminal.backend().buffer().clone(), hits)
    }

    fn briefing_app(briefing: &str) -> App {
        let mut app = App::new(None);
        app.director_briefing = Some(briefing.to_string());
        app
    }

    fn row_text(buf: &ratatui::buffer::Buffer, y: u16) -> String {
        (0..buf.area.width)
            .filter_map(|x| buf.cell((x, y)).map(|c| c.symbol().to_string()))
            .collect()
    }

    #[test]
    fn briefing_heading_links_are_clickable_and_code_stays_literal_on_both_surfaces() {
        let app = briefing_app(
            "NEEDS YOUR INPUT [T-42](ticket:T-42)\n1. a\n\nFYI [T-7](ticket:T-7)\n- b\n\n```\n[T-1](ticket:T-1)\n```\n- `[T-2](ticket:T-2)` \\[T-3\\](ticket:T-3)",
        );
        for surface in PinnedSurface::ALL {
            let (buf, hits) = render_pinned(&app, surface, Rect::new(0, 0, 62, 20));
            assert_eq!(
                link_texts(&buf, &hits, &surface.owner()),
                pairs(&[("T-42", "T-42"), ("T-7", "T-7")]),
                "{surface:?}"
            );
            assert_eq!(hits.ticket_links.len(), 2, "{surface:?}");
            for (needle, color) in [("NEEDS YOUR INPUT", Color::Red), ("FYI T-7", Color::Cyan)] {
                let pos = find_substring_pos(&buf, needle).unwrap();
                let cell = buf.cell(pos).unwrap();
                assert_eq!(cell.fg, color, "{surface:?} {needle}");
                assert!(cell.modifier.contains(Modifier::BOLD));
                // The heading link cells are on that same row.
                assert!(hits.ticket_links.iter().any(|h| h.rect.y == pos.1));
            }
            let text = buffer_to_string(&buf);
            for literal in [
                "[T-1](ticket:T-1)",
                "[T-2](ticket:T-2)",
                "[T-3](ticket:T-3)",
            ] {
                assert!(text.contains(literal), "{surface:?} {literal}:\n{text}");
            }
        }
    }

    #[test]
    fn briefing_multiline_code_span_from_marker_line_has_no_hits_on_both_surfaces() {
        // Regression (a).
        let app = briefing_app("NEEDS YOUR INPUT\n1. x\nFYI `\n[T-42](ticket:T-42)\n`");
        for surface in PinnedSurface::ALL {
            let (buf, hits) = render_pinned(&app, surface, Rect::new(0, 0, 62, 12));
            assert!(hits.ticket_links.is_empty(), "{surface:?}");
            let text = buffer_to_string(&buf);
            assert!(text.contains("[T-42](ticket:T-42)"), "{surface:?}:\n{text}");
        }
    }

    #[test]
    fn briefing_multiline_link_from_marker_line_is_one_link_on_both_surfaces() {
        // Regression (b).
        let app = briefing_app("NEEDS YOUR INPUT\n1. x\n\nFYI [long\nlabel](ticket:T-42) tail");
        for surface in PinnedSurface::ALL {
            let (buf, hits) = render_pinned(&app, surface, Rect::new(0, 0, 62, 12));
            assert_eq!(
                link_texts(&buf, &hits, &surface.owner()),
                pairs(&[("long", "T-42"), ("label", "T-42")]),
                "{surface:?}"
            );
            assert_eq!(hits.ticket_links[0].group, hits.ticket_links[1].group);
        }
    }

    #[test]
    fn briefing_single_line_indented_code_has_no_hits_or_heading_on_both_surfaces() {
        // Regression (c), inside a NEEDS section (seven spaces: code inside the list item).
        let app = briefing_app("NEEDS YOUR INPUT\n1. x\n\n       FYI [T-42](ticket:T-42)\n");
        for surface in PinnedSurface::ALL {
            let (buf, hits) = render_pinned(&app, surface, Rect::new(0, 0, 62, 12));
            assert!(hits.ticket_links.is_empty(), "{surface:?}");
            let (_, y) = find_substring_pos(&buf, "[T-42](ticket:T-42)")
                .unwrap_or_else(|| panic!("{surface:?}:\n{}", buffer_to_string(&buf)));
            for x in 0..buf.area.width {
                let cell = buf.cell((x, y)).unwrap();
                assert!(
                    !(cell.fg == Color::Cyan && cell.modifier.contains(Modifier::BOLD)),
                    "{surface:?}: heading cell on row {y}: {:?}",
                    row_text(&buf, y)
                );
            }
            let pos = find_substring_pos(&buf, "NEEDS YOUR INPUT").unwrap();
            let cell = buf.cell(pos).unwrap();
            assert_eq!(cell.fg, Color::Red);
            assert!(cell.modifier.contains(Modifier::BOLD));
        }
    }

    #[test]
    fn briefing_indented_paragraph_continuation_stays_clickable_on_both_surfaces() {
        // Regression (d): the indented line continues the marker's paragraph (indented code
        // cannot interrupt a paragraph), so the marker is body text and T-42 stays a link.
        for (briefing, color) in [
            ("FYI\n    [T-42](ticket:T-42)\n", Color::Cyan),
            ("NEEDS YOUR INPUT\n    [T-42](ticket:T-42)\n", Color::Red),
        ] {
            let app = briefing_app(briefing);
            for surface in PinnedSurface::ALL {
                let (buf, hits) = render_pinned(&app, surface, Rect::new(0, 0, 62, 12));
                assert_eq!(
                    link_texts(&buf, &hits, &surface.owner()),
                    pairs(&[("T-42", "T-42")]),
                    "{surface:?} {briefing:?}"
                );
                let text = buffer_to_string(&buf);
                assert!(!text.contains("ticket:"), "{surface:?}:\n{text}");
                let y = hits.ticket_links[0].rect.y;
                for x in 0..buf.area.width {
                    let cell = buf.cell((x, y)).unwrap();
                    assert!(
                        !(cell.fg == color && cell.modifier.contains(Modifier::BOLD)),
                        "{surface:?}: heading cell on row {y}: {:?}",
                        row_text(&buf, y)
                    );
                }
            }
        }
    }

    #[test]
    fn briefing_wrapped_link_scroll_and_narrow_panes_record_exact_visible_cells() {
        let app = briefing_app("FYI\n- see [a deliberately long label](ticket:T-9)");
        for surface in PinnedSurface::ALL {
            // Inner text width 20.
            let (buf, hits) = render_pinned(&app, surface, Rect::new(3, 1, 22, 10));
            let texts = link_texts(&buf, &hits, &surface.owner());
            assert_eq!(
                texts.len(),
                3,
                "{surface:?}: {texts:?}\n{}",
                buffer_to_string(&buf)
            );
            // One rect per wrapped row, all in one link group.
            assert!(
                hits.ticket_links
                    .windows(2)
                    .all(|w| w[0].rect.y < w[1].rect.y)
            );
            assert!(
                hits.ticket_links
                    .iter()
                    .all(|h| h.group == hits.ticket_links[0].group)
            );
            assert_eq!(
                texts
                    .iter()
                    .map(|(t, _)| t.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
                "a deliberately long label"
            );
            let inner = Rect::new(4, 1, 20, 10);
            for h in &hits.ticket_links {
                assert!(inner.contains(h.rect.as_position()), "{surface:?} {h:?}");
                assert!(h.rect.right() <= inner.right(), "{surface:?} {h:?}");
            }
        }

        let mut briefing = String::from("FYI");
        for i in 0..20 {
            briefing.push_str(&format!("\n- item {i} [T-{i}](ticket:T-{i})"));
        }
        let mut app = briefing_app(&briefing);
        app.briefing_scroll = 5;
        app.feed_pinned_scroll = 5;
        for surface in PinnedSurface::ALL {
            let area = Rect::new(0, 0, 22, 8);
            let (buf, hits) = render_pinned(&app, surface, area);
            let texts = link_texts(&buf, &hits, &surface.owner());
            assert_eq!(texts.len(), 8, "{surface:?}: {texts:?}");
            for (text, id) in &texts {
                assert_eq!(text, id, "{surface:?}");
            }
            assert!(!texts.iter().any(|(_, id)| id == "T-0" || id == "T-19"));
            for h in &hits.ticket_links {
                assert!(h.rect.y < area.bottom() && h.rect.right() < area.right());
            }
        }
    }

    fn feeds_general_app(briefing: &str) -> App {
        let mut app = briefing_app(briefing);
        app.channels_open = true;
        app.channels_focus = ChannelsFocus::View;
        app.selected_feed = FeedLoadTarget::Channel("general".to_string());
        app.loaded_channel_id = Some("general".to_string());
        app.loaded_channel_pinned_summary = Some(briefing.to_string());
        app
    }

    fn mouse(
        app: &mut App,
        kind: MouseEventKind,
        pos: Position,
        hits: &HitRegions,
    ) -> crate::tui::app::AppAction {
        app.handle_mouse(
            MouseEvent {
                kind,
                column: pos.x,
                row: pos.y,
                modifiers: KeyModifiers::NONE,
            },
            hits,
        )
    }

    #[test]
    fn briefing_link_hover_highlights_its_rects_and_click_opens_the_ticket() {
        let briefing = "NEEDS YOUR INPUT\n1. x\n\nFYI [long\nlabel](ticket:T-42) tail\n\nFYI [T-7](ticket:T-7)";
        let mut done = mk_ticket("T-42", "Shipped thing");
        done.status = "done".to_string();
        for mut app in [briefing_app(briefing), feeds_general_app(briefing)] {
            app.tickets = vec![done.clone(), mk_ticket("T-7", "Other")];
            let owner = app.link_owner().unwrap();
            let (buf, hits, _) = render_with_hits(&app, 140, 40);
            let texts = link_texts(&buf, &hits, &owner);
            assert_eq!(
                texts,
                pairs(&[("long", "T-42"), ("label", "T-42"), ("T-7", "T-7")]),
                "{owner:?}"
            );
            let t42: Vec<&TicketLinkHit> = hits
                .ticket_links
                .iter()
                .filter(|h| matches!(&h.target, LinkTarget::Ticket(id) if id == "T-42"))
                .collect();
            let t7 = hits
                .ticket_links
                .iter()
                .find(|h| matches!(&h.target, LinkTarget::Ticket(id) if id == "T-7"))
                .unwrap();

            mouse(
                &mut app,
                MouseEventKind::Moved,
                t42[1].rect.as_position(),
                &hits,
            );
            assert_eq!(
                app.hovered_ticket_link.as_ref().map(|(o, _)| o),
                Some(&owner)
            );
            let (hovered, hits, _) = render_with_hits(&app, 140, 40);
            for h in &t42 {
                for x in h.rect.x..h.rect.right() {
                    let cell = hovered.cell((x, h.rect.y)).unwrap();
                    assert_eq!((cell.fg, cell.bg), (Color::Black, Color::Cyan), "{owner:?}");
                    assert!(cell.modifier.contains(Modifier::UNDERLINED));
                }
            }
            let other = hovered.cell(t7.rect.as_position()).unwrap();
            assert_ne!(other.bg, Color::Cyan, "{owner:?}");

            mouse(&mut app, MouseEventKind::Moved, Position::new(0, 0), &hits);
            assert!(app.hovered_ticket_link.is_none());

            // Links in selectable panes open on release (Decision 1).
            mouse(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                t42[0].rect.as_position(),
                &hits,
            );
            assert_ne!(app.active_tab(), ScreenTab::Tickets, "{owner:?}");
            mouse(
                &mut app,
                MouseEventKind::Up(MouseButton::Left),
                t42[0].rect.as_position(),
                &hits,
            );
            assert_eq!(app.active_tab(), ScreenTab::Tickets, "{owner:?}");
            assert_eq!(app.selected_ticket_id.as_deref(), Some("T-42"));
            assert_eq!(app.pinned_ticket_id.as_deref(), Some("T-42"));
            assert_eq!(app.tickets_focus, TicketsFocus::Detail);
            let text = buffer_to_string(&render_app_buffer(&app, 140, 40));
            assert!(text.contains("T-42 Shipped thing"), "{text}");
        }
    }

    #[test]
    fn message_body_links_and_ticket_chips_are_recorded_on_dashboard_and_feeds() {
        let mut msg =
            make_message("see [T-42](ticket:T-42) and [wrapped long ticket label](ticket:T-7)");
        msg.attachments = vec![crate::board::Attachment {
            kind: "ticket".to_string(),
            reference: "ENG-123456789012345678".to_string(),
        }];

        let mut dash = App::new(None);
        dash.director_messages = vec![msg.clone()];
        let (buf, hits, _) = render_with_hits(&dash, 120, 30);
        let texts = link_texts(&buf, &hits, &LinkOwner::Dashboard);
        assert!(texts.contains(&pairs(&[("T-42", "T-42")])[0]), "{texts:?}");
        assert!(
            texts
                .iter()
                .any(|(t, id)| id == "ENG-123456789012345678" && t.starts_with("[ticket:ENG-")),
            "{texts:?}"
        );
        let joined: String = texts
            .iter()
            .filter(|(_, id)| id == "T-7")
            .map(|(t, _)| t.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(joined, "wrapped long ticket label");

        let mut feeds = two_channel_feeds_app();
        feeds.channels_focus = ChannelsFocus::View;
        feeds.loaded_channel_id = Some("a".to_string());
        let mut chan_msg = msg.clone();
        chan_msg.channel_id = "a".to_string();
        feeds.loaded_channel_messages = vec![chan_msg];
        feeds.loaded_channel_pinned_summary = Some("Stage: see [T-5](ticket:T-5)".to_string());
        let (buf, hits, _) = render_with_hits(&feeds, 140, 32);
        let owner = LinkOwner::Channel("a".to_string());
        let texts = link_texts(&buf, &hits, &owner);
        for want in [("T-42", "T-42"), ("T-5", "T-5")] {
            assert!(texts.contains(&pairs(&[want])[0]), "{texts:?}");
        }
        assert!(hits.ticket_links.iter().all(|h| h.owner == owner));
    }

    #[test]
    fn wrapped_ticket_chip_links_the_full_reference() {
        let mut msg = make_message("body");
        msg.attachments = vec![
            image_att("0123456789abcdef"),
            crate::board::Attachment {
                kind: "ticket".to_string(),
                reference: "ENG-123456789012345678".to_string(),
            },
        ];
        let lines = render_message_lines_inner(&[msg], 40, false, Tz::UTC);
        assert_eq!(lines.targets, vec!["ENG-123456789012345678"]);
        assert_eq!(lines.links.len(), 1);
        let seg = lines.links[0];
        // Lead line, then each chip on its own body-indented row.
        assert_eq!(seg.line, 2, "{:?}", lines.lines);
        assert_eq!(seg.col, 2);
        let text = line_text(&lines.lines[2]);
        assert_eq!(&text[seg.col..], "[ticket:ENG-1234567890123…]");
        assert_eq!(seg.width, display_width(&text[seg.col..]));
        let style = lines.lines[2].spans.last().unwrap().style;
        assert!(style.add_modifier.contains(Modifier::UNDERLINED));
    }

    fn issue_app(ticket: crate::board::Ticket) -> App {
        let mut app = App::new(None);
        app.tickets = vec![ticket];
        for key in crate::tui::app::parse_key_sequence("2").unwrap() {
            app.handle_key(key);
        }
        app
    }

    #[test]
    fn issue_body_and_metadata_links_are_recorded_with_exact_cells() {
        let mut ticket = mk_ticket("T-1", "Linked issue");
        ticket.parent_id = Some("T-9".to_string());
        ticket.blocked_by = vec!["T-2".to_string(), "T-3".to_string()];
        ticket.blockers_resolved = false;
        ticket.body = "Body [修正バグ](ticket:T-20)\n\n| L | R | C |\n|:--|--:|:-:|\n| [a](ticket:T-30) | [bb](ticket:T-40) | [c](ticket:T-50) |\n| long cell | x | middle |".to_string();
        let app = issue_app(ticket);
        let owner = LinkOwner::Ticket("T-1".to_string());
        let (buf, hits, _) = render_with_hits(&app, 120, 35);
        assert_eq!(
            link_texts(&buf, &hits, &owner),
            pairs(&[
                ("T-9", "T-9"),
                ("T-2", "T-2"),
                ("T-3", "T-3"),
                ("修正バグ", "T-20"),
                ("a", "T-30"),
                ("bb", "T-40"),
                ("c", "T-50"),
            ])
        );
        let blocker = hits
            .ticket_links
            .iter()
            .find(|h| matches!(&h.target, LinkTarget::Ticket(id) if id == "T-2"))
            .unwrap();
        let cell = buf.cell(blocker.rect.as_position()).unwrap();
        assert_eq!(cell.fg, Color::Red);
        assert!(cell.modifier.contains(Modifier::UNDERLINED));

        // A truncated metadata line never records a rect past the visible text.
        let mut ticket = mk_ticket("T-1", "Linked issue");
        ticket.labels = vec!["a-very-long-label-name".to_string(); 2];
        ticket.blocked_by = vec!["T-2".to_string(), "T-33333".to_string(), "T-4".to_string()];
        let app = issue_app(ticket);
        let detail = |w: u16| {
            let (buf, hits, _) = render_with_hits(&app, w, 35);
            (buf, hits)
        };
        for width in [70u16, 80, 90, 100] {
            let (buf, hits) = detail(width);
            let area = hits.tickets_detail.unwrap();
            for (text, id) in link_texts(&buf, &hits, &owner) {
                assert!(
                    !text.is_empty() && id.starts_with(&text),
                    "{width}: {text:?} {id}"
                );
                assert!(!text.contains('…'), "{width}: {text:?}");
            }
            for h in &hits.ticket_links {
                assert!(h.rect.right() < area.right(), "{width}: {h:?}");
            }
        }
    }

    #[test]
    fn scroll_below_indicator_shows_cyan_arrow_and_muted_line_count_when_scrolled_up() {
        let mut app = App::new(None);
        app.director_messages = (0..25)
            .map(|i| make_message(&format!("message number {i}")))
            .collect();

        // Following bottom: no scroll indicator on composer divider.
        app.director_chat_follow_bottom = true;
        let (buf_bottom, hits, _) = render_with_hits(&app, 110, 32);
        let txt_bottom = buffer_to_string(&buf_bottom);
        assert!(
            !txt_bottom.contains("↓ "),
            "unexpected scroll indicator at bottom:\n{txt_bottom}"
        );
        assert!(hits.director_chat_max_scroll > 5);

        // Scrolled up by 1 line: singular `↓ 1 line`, cyan arrow, muted dark-gray text.
        app.director_chat_follow_bottom = false;
        app.director_chat_scroll = hits.director_chat_max_scroll - 1;
        let (buf_one, _, _) = render_with_hits(&app, 110, 32);
        let pos_one = find_substring_pos(&buf_one, "↓ 1 line").expect("singular indicator");
        assert_eq!(
            buf_one.cell((pos_one.0, pos_one.1)).unwrap().fg,
            Color::Cyan
        );
        assert_eq!(
            buf_one.cell((pos_one.0 + 2, pos_one.1)).unwrap().fg,
            Color::DarkGray
        );

        // Scrolled up by 7 lines: plural `↓ 7 lines` and preserves left `draft` tag on divider.
        app.director_chat_scroll = hits.director_chat_max_scroll - 7;
        app.draft_for_mut("general").insert_str("unsent");
        let (buf_many, _, _) = render_with_hits(&app, 110, 32);
        let pos_many = find_substring_pos(&buf_many, "↓ 7 lines").expect("plural indicator");
        let divider_row = cells_text(&buf_many, Rect::new(0, pos_many.1, 110, 1));
        assert!(divider_row.contains(" draft "), "{divider_row}");
        assert!(divider_row.contains(" ↓ 7 lines ┤"), "{divider_row}");
    }

    #[test]
    fn issue_and_channel_headers_link_bidirectionally_with_exact_cells() {
        let mut build = sample_build("t-42-auth", "active", "coding", None, None, "passed");
        build.ticket_id = Some("T-42".to_string());
        let ch_id = "t-42-auth".to_string();

        let mut app = App::new(None);
        app.builds = vec![build.clone()];
        app.channels = vec![
            TuiChannelSummary {
                id: "general".to_string(),
                kind: "repo".to_string(),
                build_id: None,
                pinned_summary: None,
                peer: None,
                archived_at: None,
            },
            TuiChannelSummary {
                id: ch_id.clone(),
                kind: "build".to_string(),
                build_id: Some(build.id.clone()),
                pinned_summary: None,
                peer: None,
                archived_at: None,
            },
        ];
        app.tickets = vec![mk_ticket("T-42", "Auth flow")];

        // 1. Tickets detail header renders `channel: #t-42-auth` and links to Channels.
        for key in crate::tui::app::parse_key_sequence("2").unwrap() {
            app.handle_key(key);
        }
        assert_eq!(app.active_tab(), ScreenTab::Tickets);
        let (buf, hits, _) = render_with_hits(&app, 120, 30);
        let ch_hit = hits
            .ticket_links
            .iter()
            .find(|h| matches!(&h.target, LinkTarget::Channel(c) if c == &ch_id))
            .unwrap_or_else(|| panic!("missing channel link in:\n{}", buffer_to_string(&buf)))
            .clone();
        assert_eq!(rect_text(&buf, ch_hit.rect), format!("#{ch_id}"));
        assert_eq!(ch_hit.owner, LinkOwner::Ticket("T-42".to_string()));

        // Clicking the channel link (Down + Up in selectable TicketMeta) opens Channels on that channel.
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle_mouse(
                MouseEvent {
                    kind,
                    column: ch_hit.rect.x,
                    row: ch_hit.rect.y,
                    modifiers: KeyModifiers::NONE,
                },
                &hits,
            );
        }
        assert_eq!(app.active_tab(), ScreenTab::Channels);
        assert_eq!(app.selected_feed, FeedLoadTarget::Channel(ch_id.clone()));

        // 2. Channels `#t-42-auth` header renders `ticket: T-42` / `T-42` and links back to Tickets.
        app.loaded_channel_id = Some(ch_id.clone());
        app.loaded_channel_build = Some(build);
        let (buf, hits, _) = render_with_hits(&app, 120, 30);
        let issue_hit = hits
            .ticket_links
            .iter()
            .find(|h| matches!(&h.target, LinkTarget::Ticket(id) if id == "T-42"))
            .unwrap_or_else(|| panic!("missing ticket link in:\n{}", buffer_to_string(&buf)))
            .clone();
        assert_eq!(rect_text(&buf, issue_hit.rect), "T-42");
        assert_eq!(issue_hit.owner, LinkOwner::Channel(ch_id));
        let header_row = cells_text(&buf, Rect::new(0, issue_hit.rect.y, 120, 1));
        assert!(header_row.contains("ticket: T-42"), "{header_row}");
        assert!(!header_row.contains("issue:"), "{header_row}");

        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: issue_hit.rect.x,
                row: issue_hit.rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &hits,
        );
        assert_eq!(app.active_tab(), ScreenTab::Tickets);
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-42"));
    }

    #[test]
    fn build_channel_header_ticket_label_drops_under_width_pressure_and_stays_clickable() {
        let mut build = sample_build("t-42-auth", "active", "coding", None, None, "passed");
        build.ticket_id = Some("T-42".to_string());
        let ch_id = "t-42-auth".to_string();
        let full_branch = "ab/t-42-auth → main-v2";

        // Tier widths from the constructed header: Tier 1 keeps the `ticket: ` label; Tier 2
        // drops word labels but keeps the full branch and the bare `T-42` link at column 0.
        let (wide, wide_link) = build_header_line_1(&build, 10_000);
        let tier1_w = wide.width();
        let wide_text = line_text(&wide);
        assert!(wide_text.starts_with("ticket: T-42"), "{wide_text}");
        assert_eq!(wide_link, Some((8, 4, "T-42".to_string())));
        let (tier2, tier2_link) = build_header_line_1(&build, tier1_w - 1);
        let tier2_w = tier2.width();
        let tier2_text = line_text(&tier2);
        assert!(tier2_text.starts_with("T-42"), "{tier2_text}");
        assert!(!tier2_text.contains("ticket: "), "{tier2_text}");
        assert!(tier2_text.contains(full_branch), "{tier2_text}");
        assert_eq!(tier2_link, Some((0, 4, "T-42".to_string())));
        assert!(tier2_w < tier1_w);
        assert_eq!(
            line_text(&build_header_line_1(&build, tier2_w).0),
            tier2_text
        );

        let mut app = App::new(None);
        app.builds = vec![build.clone()];
        app.channels = vec![TuiChannelSummary {
            id: ch_id.clone(),
            kind: "build".to_string(),
            build_id: Some(build.id.clone()),
            pinned_summary: None,
            peer: None,
            archived_at: None,
        }];
        app.tickets = vec![mk_ticket("T-42", "Auth flow")];
        app.open_channel_link(&ch_id);
        assert_eq!(app.active_tab(), ScreenTab::Channels);
        app.loaded_channel_id = Some(ch_id.clone());
        app.loaded_channel_build = Some(build);

        // Pick the first terminal width whose rendered header (feed pane minus borders and
        // padding) lands in the Tier 2 window: Tier 2 fits, Tier 1 does not.
        let (width, buf, hits) = (40u16..=200)
            .find_map(|w| {
                let (buf, hits, _) = render_with_hits(&app, w, 30);
                let header_w = hits.modal_view?.width.saturating_sub(4) as usize;
                (tier2_w <= header_w && header_w < tier1_w).then_some((w, buf, hits))
            })
            .expect("a terminal width renders a Tier 2 build header");
        let view = hits.modal_view.unwrap();
        let ticket_hit = hits
            .ticket_links
            .iter()
            .find(|h| matches!(&h.target, LinkTarget::Ticket(id) if id == "T-42"))
            .unwrap_or_else(|| {
                panic!(
                    "missing ticket link at {width}:\n{}",
                    buffer_to_string(&buf)
                )
            })
            .clone();
        let header_row = cells_text(&buf, Rect::new(view.x, ticket_hit.rect.y, view.width, 1));
        assert!(!header_row.contains("ticket: "), "{header_row}");
        assert!(header_row.contains(full_branch), "{header_row}");
        assert_eq!(rect_text(&buf, ticket_hit.rect), "T-42");
        assert_eq!(ticket_hit.rect.x, view.x + 2, "{header_row}");
        assert_eq!(ticket_hit.owner, LinkOwner::Channel(ch_id));

        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: ticket_hit.rect.x,
                row: ticket_hit.rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &hits,
        );
        assert_eq!(app.active_tab(), ScreenTab::Tickets);
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-42"));
    }

    #[test]
    fn tickets_tab_empty_state_says_no_open_tickets() {
        let mut app = App::new(None);
        for key in crate::tui::app::parse_key_sequence("2").unwrap() {
            app.handle_key(key);
        }
        assert_eq!(app.active_tab(), ScreenTab::Tickets);
        let (buf, _, _) = render_with_hits(&app, 120, 30);
        let txt = buffer_to_string(&buf);
        assert!(txt.contains("┌ Tickets ─"), "{txt}");
        assert!(txt.contains("┌ Ticket ─"), "{txt}");
        assert!(txt.contains("(no open tickets)"), "{txt}");
        assert!(!txt.to_lowercase().contains("issue"), "{txt}");
    }
}

#[cfg(test)]
mod schedule_author_tests {
    use super::*;
    #[test]
    fn scheduled_author_uses_muted_badge() {
        let spans = author_header_spans("schedule:check-feedback");
        assert_eq!(spans[0].content, "check-feedback [schedule]");
        assert_eq!(spans[0].style.fg, Some(Color::DarkGray));
        assert_eq!(author_header_spans("director")[0].content, "director");
    }
}
