//! Pure `ratatui` Mission Control renderer shared by `CrosstermBackend` and `TestBackend`.
//!
//! Layout:
//! - Top header bar (1 line: product badge + ticket pipeline summary)
//! - Build mode (home screen): full-width Builds Gantt pane (integration branch tree +
//!   phase-colored timeline) above a responsive Director section (Briefing + `@director`
//!   chat with an inline auto-expanding composer)
//! - Full-screen Feed mode (`#channels` + running `@agents`, zero unread badges) toggled
//!   via `f` or `Enter`/double-click on a build

use chrono::{DateTime, Duration as ChronoDuration, Local, Utc};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Padding, Paragraph, Wrap};

use crate::board::{Build, Message};
use crate::stream::TurnStreamEvent;

use super::app::{
    App, BuildTreeRow, FeedItem, FeedModalFocus, FocusPane, GanttWindow, HitRegions, StatusTone,
    ZoomPane,
};
use super::composer::ComposerGeometry;
use super::data::FeedLoadTarget;

/// Minimum terminal width to render Briefing and `@director` chat side-by-side;
/// narrower terminals stack them vertically automatically.
const SIDE_BY_SIDE_MIN_WIDTH: u16 = 96;

pub fn render(frame: &mut Frame, app: &App) -> HitRegions {
    let mut hits = HitRegions::default();
    let area = frame.area();
    if area.width < 12 || area.height < 8 {
        return hits;
    }

    if app.feeds_open {
        // Full-screen Feed mode (Esc / f / click `← Builds` returns to Build mode).
        let vertical = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // top bar with back-to-builds pill
                Constraint::Min(6),    // full-screen Feeds sidebar + feed view
                Constraint::Length(1), // footer hints
            ])
            .split(area);

        render_header(frame, vertical[0], app, &mut hits);
        render_feeds_screen(frame, vertical[1], app, &mut hits);
        render_footer(frame, vertical[2], app);
    } else {
        // Build mode (home screen): Builds Gantt + responsive Briefing / (@director chat + input).
        let vertical = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // top status bar
                Constraint::Min(6),    // main body (Builds Gantt + Director section)
                Constraint::Length(1), // footer hints
            ])
            .split(area);

        render_header(frame, vertical[0], app, &mut hits);
        render_body(frame, vertical[1], app, &mut hits);
        render_footer(frame, vertical[2], app);
    }

    hits
}

fn render_header(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    let active_tickets = app
        .tickets
        .iter()
        .filter(|t| t.status == "in_progress")
        .count();
    let queued_tickets = app.tickets.iter().filter(|t| t.status == "ready").count();
    let triage_tickets = app.tickets.iter().filter(|t| t.status == "triage").count();

    let mut left_spans = vec![Span::styled(
        "Autobuild 2.0",
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )];

    if let Some(fixture) = &app.fixture_label {
        left_spans.push(Span::styled(
            format!(" [FIXTURE: {fixture}]"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(url) = &app.web_url {
        left_spans.push(Span::styled(
            format!(" [Web: {url}]"),
            Style::default().fg(Color::Cyan),
        ));
    }
    if app.feeds_open {
        let before_w: usize = left_spans.iter().map(|s| s.content.chars().count()).sum();
        let pill = "  [← Builds]";
        left_spans.push(Span::styled(
            pill,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        let pill_x = area.x.saturating_add((before_w + 2) as u16);
        let pill_w = (pill.chars().count().saturating_sub(2)) as u16;
        if pill_x < area.x + area.width {
            hits.back_to_builds = Some(Rect {
                x: pill_x,
                y: area.y,
                width: pill_w.min((area.x + area.width).saturating_sub(pill_x)),
                height: 1,
            });
        }
    }

    // Right-hand ticket pipeline summary (info not duplicated in the builds table)
    let right_spans: Vec<Span> = vec![
        Span::styled(
            format!("{active_tickets} active"),
            Style::default().fg(Color::White),
        ),
        Span::styled(" · ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{queued_tickets} queued"),
            Style::default().fg(if queued_tickets > 0 {
                Color::Cyan
            } else {
                Color::DarkGray
            }),
        ),
        Span::styled(" · ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{triage_tickets} triage"),
            Style::default().fg(if triage_tickets > 0 {
                Color::Yellow
            } else {
                Color::DarkGray
            }),
        ),
    ];

    let left_len: usize = left_spans.iter().map(|s| s.content.chars().count()).sum();
    let right_len: usize = right_spans.iter().map(|s| s.content.chars().count()).sum();
    let total_w = area.width as usize;

    let mut all_spans = left_spans;
    if total_w > left_len + right_len + 2 {
        all_spans.push(Span::raw(" ".repeat(total_w - left_len - right_len)));
        all_spans.extend(right_spans);
    } else if total_w > left_len + 3 {
        all_spans.push(Span::raw("  "));
        all_spans.extend(right_spans);
    }

    frame.render_widget(Paragraph::new(Line::from(all_spans)), area);
}

fn render_body(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    match app.zoom {
        ZoomPane::Builds => {
            render_builds_gantt(frame, area, app, hits);
        }
        ZoomPane::Briefing => {
            render_briefing_pane(frame, area, app, hits);
        }
        ZoomPane::DirectorChat => {
            render_director_chat_column(frame, area, app, hits);
        }
        ZoomPane::None => {
            let visible_count = app.visible_build_rows().len().max(1);
            // borders (2) + ruler (1) + builds + legend (1)
            let ideal_builds_h = (2 + 1 + visible_count + 1) as u16;
            let pct = if area.width >= SIDE_BY_SIDE_MIN_WIDTH {
                50
            } else {
                42
            };
            let max_builds_h = ((area.height as u32 * pct) / 100).max(7) as u16;
            let builds_h = ideal_builds_h
                .clamp(7, max_builds_h)
                .min(area.height.saturating_sub(8).max(5));

            let split = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(builds_h), Constraint::Min(6)])
                .split(area);

            render_builds_gantt(frame, split[0], app, hits);
            render_director_section(frame, split[1], app, hits);
        }
    }
}

fn pane_block(title: String, focused: bool) -> Block<'static> {
    let border_style = if focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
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

fn with_pane_hints(block: Block<'static>, hints: &str) -> Block<'static> {
    if hints.is_empty() {
        return block;
    }
    let style = Style::default()
        .fg(Color::DarkGray)
        .remove_modifier(Modifier::BOLD);
    block.title_bottom(Line::from(Span::styled(format!(" {hints} "), style)).right_aligned())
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
}

fn parse_rfc3339_utc(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn round_up_window_secs(raw_secs: i64) -> i64 {
    const BUCKETS: &[i64] = &[10 * 60, 15 * 60, 20 * 60, 30 * 60, 45 * 60, 60 * 60];
    for &b in BUCKETS {
        if raw_secs <= b {
            return b;
        }
    }
    60 * 60
}

fn compute_gantt_window_secs(app: &App, visible: &[BuildTreeRow<'_>], now: DateTime<Utc>) -> i64 {
    if let GanttWindow::Minutes(m) = app.gantt_window {
        return (m.max(1)) * 60;
    }

    let mut max_age: i64 = 0;
    for row in visible {
        let b = row.build;
        if let Some(created) = parse_rfc3339_utc(&b.created_at) {
            max_age = max_age.max((now - created).num_seconds());
        }
        if let Some(turns) = app.build_turn_runs.get(&b.id)
            && let Some(first) = turns.first()
            && let Some(started) = parse_rfc3339_utc(&first.started_at)
        {
            max_age = max_age.max((now - started).num_seconds());
        }
        for ts in &row.landed_timestamps {
            if let Some(dt) = parse_rfc3339_utc(ts) {
                max_age = max_age.max((now - dt).num_seconds());
            }
        }
    }
    round_up_window_secs(max_age)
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

fn build_end_time(b: &Build, now: DateTime<Utc>) -> DateTime<Utc> {
    if matches!(b.status.as_str(), "merged" | "aborted") {
        parse_rfc3339_utc(&b.updated_at).unwrap_or(now)
    } else {
        now
    }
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

fn render_builds_gantt(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    hits.builds_pane = Some(area);
    let focused = !app.feeds_open && app.focus == FocusPane::Builds;
    let rows = app.visible_build_rows();
    let now = Utc::now();
    let window_secs = compute_gantt_window_secs(app, &rows, now);

    let all_tag = if app.show_all_builds { " · all" } else { "" };
    let zoom_tag = if app.zoom == ZoomPane::Builds {
        " · ZOOM"
    } else {
        ""
    };
    let focus_marker = if focused { "[*] " } else { "" };
    let visible_total = app.visible_builds().len();
    let title = format!(
        "{focus_marker}Builds ({visible_total}/{} · window:{}{all_tag}{zoom_tag})",
        app.builds.len(),
        format_axis_duration(window_secs),
    );

    let has_integration = rows.iter().any(|r| r.is_integration_branch);
    let fold_hint = if has_integration {
        "Space fold · "
    } else {
        ""
    };
    let all_hint = if app.show_all_builds {
        "a active only"
    } else {
        "a completed"
    };
    let pane_hints = format!("↑/↓ select · Enter feed · {fold_hint}{all_hint} · [/] window");
    let block = with_pane_hints(pane_block(title, focused), &pane_hints);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 20 || inner.height < 2 {
        return;
    }

    let show_legend = inner.height >= 3;

    // Adaptive column geometry: strictly BUILD + STATUS + full-width Gantt bar.
    let total_w = inner.width as usize;
    let slug_w: usize = if total_w >= 115 {
        32
    } else if total_w >= 90 {
        26
    } else {
        20
    };
    let status_w: usize = 11;
    // prefix = "▸ " (2) + slug + " " + status + " "
    let prefix_w = 2 + slug_w + 1 + status_w + 1;
    let bar_w = total_w.saturating_sub(prefix_w).max(8);

    let mut lines: Vec<Line> = Vec::with_capacity(inner.height as usize);

    // 1. Time-axis ruler aligned to the exact Gantt column start (right=NOW)
    lines.push(build_ruler_line(
        prefix_w,
        bar_w,
        window_secs,
        slug_w,
        status_w,
    ));

    // Reserve bottom row for legend
    let bottom_reserved = usize::from(show_legend);
    let max_build_rows = (inner.height as usize)
        .saturating_sub(1 + bottom_reserved)
        .max(1);

    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no active builds — press `a` to show completed or message @director below)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        let sel_idx = app.selected_build_index().unwrap_or(0);
        let scroll_start = if sel_idx >= max_build_rows {
            sel_idx + 1 - max_build_rows
        } else {
            0
        };

        for (offset, row) in rows
            .iter()
            .skip(scroll_start)
            .take(max_build_rows)
            .enumerate()
        {
            let screen_y = inner.y + 1 + offset as u16;
            hits.build_rows.push((screen_y, row.build.slug.clone()));
            let is_selected = scroll_start + offset == sel_idx;
            let is_hovered = !app.feeds_open
                && app.hovered_build_slug.as_deref() == Some(row.build.slug.as_str());
            lines.push(build_gantt_row(
                app,
                row,
                is_selected,
                is_hovered,
                focused,
                slug_w,
                status_w,
                bar_w,
                window_secs,
                now,
            ));
        }
    }

    // Pad blank lines so the Legend anchors cleanly at the bottom of the Builds pane
    let target_before_bottom = (inner.height as usize).saturating_sub(bottom_reserved);
    while lines.len() < target_before_bottom {
        lines.push(Line::from(""));
    }

    if show_legend {
        lines.push(Line::from(vec![
            Span::raw(" "),
            Span::styled("●", Style::default().fg(Color::Cyan)),
            Span::styled(" plan  ", Style::default().fg(Color::DarkGray)),
            Span::styled("●", Style::default().fg(Color::Magenta)),
            Span::styled(" review  ", Style::default().fg(Color::DarkGray)),
            Span::styled("●", Style::default().fg(Color::Blue)),
            Span::styled(" code  ", Style::default().fg(Color::DarkGray)),
            Span::styled("●", Style::default().fg(Color::Green)),
            Span::styled(" test  ", Style::default().fg(Color::DarkGray)),
            Span::styled("◆", Style::default().fg(Color::Green)),
            Span::styled(" landed  ", Style::default().fg(Color::DarkGray)),
            Span::styled("▒", Style::default().fg(Color::Red)),
            Span::styled(" blocked  ", Style::default().fg(Color::DarkGray)),
            Span::styled("░", Style::default().fg(Color::Yellow)),
            Span::styled(" wait", Style::default().fg(Color::DarkGray)),
        ]));
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn build_ruler_line(
    prefix_w: usize,
    bar_w: usize,
    window_secs: i64,
    slug_w: usize,
    status_w: usize,
) -> Line<'static> {
    let mut header = format!("  {:<slug_w$} {:<status_w$} ", "BUILD", "STATUS");
    let cur_len = header.chars().count();
    if cur_len < prefix_w {
        header.push_str(&" ".repeat(prefix_w - cur_len));
    }

    // Wall-clock axis ruler ending at NOW
    let mut ruler_chars: Vec<char> = vec!['─'; bar_w];
    let l0 = format!("-{}", format_axis_duration(window_secs));
    let l1 = format!("-{}", format_axis_duration((window_secs * 2) / 3));
    let l2 = format!("-{}", format_axis_duration(window_secs / 3));
    let l3 = "NOW".to_string();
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

#[allow(clippy::too_many_arguments)]
fn build_gantt_row(
    app: &App,
    row: &BuildTreeRow<'_>,
    is_selected: bool,
    is_hovered: bool,
    pane_focused: bool,
    slug_w: usize,
    status_w: usize,
    bar_w: usize,
    window_secs: i64,
    now: DateTime<Utc>,
) -> Line<'static> {
    let b = row.build;
    let row_bg = if is_selected && pane_focused {
        Some(Color::Rgb(35, 45, 60))
    } else if is_selected {
        Some(Color::Rgb(28, 32, 40))
    } else if is_hovered {
        Some(Color::Rgb(22, 27, 35))
    } else {
        None
    };

    let apply_bg = |mut style: Style| {
        if let Some(bg) = row_bg {
            style = style.bg(bg);
        }
        style
    };

    let pointer = if is_selected { "▸ " } else { "  " };
    let pointer_style = apply_bg(if is_selected && pane_focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else if is_selected {
        Style::default().fg(Color::Gray)
    } else {
        Style::default().fg(Color::DarkGray)
    });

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
    let count_suffix = if row.is_integration_branch {
        format!(" ({}/{})", row.landed_children, row.total_children)
    } else {
        String::new()
    };

    let reserved_chars =
        tree_prefix.chars().count() + branch_glyph.chars().count() + count_suffix.chars().count();
    let slug_budget = slug_w.saturating_sub(reserved_chars).max(6);
    let slug_part = truncate_ellipsis(&b.slug, slug_budget);
    let used_chars = reserved_chars + slug_part.chars().count();
    let slug_pad = " ".repeat(slug_w.saturating_sub(used_chars));

    let slug_style = apply_bg(if matches!(b.status.as_str(), "merged" | "aborted") {
        Style::default().fg(Color::DarkGray)
    } else if row.is_integration_branch {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else if is_selected {
        Style::default()
            .fg(Color::White)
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
        Span::styled(slug_part, slug_style),
        Span::styled(count_suffix, apply_bg(Style::default().fg(Color::DarkGray))),
        Span::styled(slug_pad, apply_bg(Style::default())),
        Span::styled(" ", apply_bg(Style::default())),
    ];

    if let Some(actor) = &status.active_actor {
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

    let bar_spans = render_gantt_bar_spans(app, row, bar_w, window_secs, now, row_bg);
    spans.extend(bar_spans);

    Line::from(spans)
}

fn render_gantt_bar_spans(
    app: &App,
    row: &BuildTreeRow<'_>,
    bar_w: usize,
    window_secs: i64,
    now: DateTime<Utc>,
    row_bg: Option<Color>,
) -> Vec<Span<'static>> {
    if bar_w == 0 {
        return Vec::new();
    }

    let b = row.build;
    let window_f = (window_secs.max(1)) as f64;
    let build_start = earliest_build_time(app, b).unwrap_or(now);
    let build_end = build_end_time(b, now);

    let axis_start = now - ChronoDuration::seconds(window_secs);
    let axis_end = now;

    let map_col = |dt: DateTime<Utc>| -> isize {
        let secs = (dt - axis_start).num_milliseconds() as f64 / 1000.0;
        ((secs / window_f) * bar_w as f64).floor() as isize
    };

    let mut cells: Vec<(char, Color)> = vec![(' ', Color::DarkGray); bar_w];

    // 1. Base span for the build's lifecycle
    let b_start_col = map_col(build_start).clamp(0, bar_w as isize) as usize;
    let b_end_col = map_col(build_end).clamp(0, bar_w as isize) as usize;
    let b_end_col =
        if b_end_col <= b_start_col && build_end >= axis_start && build_start <= axis_end {
            (b_start_col + 1).min(bar_w)
        } else {
            b_end_col
        };

    let base_ch = if row.is_integration_branch {
        '─'
    } else {
        '·'
    };
    let base_color = if row.is_integration_branch {
        Color::Yellow
    } else {
        Color::DarkGray
    };
    for cell in cells.iter_mut().take(b_end_col).skip(b_start_col) {
        *cell = (base_ch, base_color);
    }

    // 2. Overlay real phase segments from `turn_runs`
    let turns = app
        .build_turn_runs
        .get(&b.id)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut last_turn_end_col: usize = b_start_col;
    for turn in turns {
        let Some(t_start) = parse_rfc3339_utc(&turn.started_at) else {
            continue;
        };
        let t_end = turn
            .ended_at
            .as_deref()
            .and_then(parse_rfc3339_utc)
            .unwrap_or(now);

        if t_end < axis_start || t_start > axis_end {
            continue;
        }

        let c0 = map_col(t_start).clamp(0, (bar_w - 1) as isize) as usize;
        let c1 = map_col(t_end).clamp(0, bar_w as isize) as usize;
        let c1 = c1.max((c0 + 1).min(bar_w));

        let phase = GanttPhase::from_actor(&turn.actor);
        let color = phase.color();
        for cell in cells.iter_mut().take(c1).skip(c0) {
            *cell = ('█', color);
        }
        last_turn_end_col = last_turn_end_col.max(c1);
    }

    // 3. If a non-integration build has no recorded turn_runs yet, show its stage color
    if !row.is_integration_branch && turns.is_empty() && b_end_col > b_start_col {
        let fallback_color = match b.stage.as_str() {
            "planning" => Color::Cyan,
            "plan_review" | "code_review" | "review" => Color::Magenta,
            "coding" => Color::Blue,
            "testing" => Color::Green,
            "merging" => Color::Yellow,
            _ => Color::Gray,
        };
        for cell in cells.iter_mut().take(b_end_col).skip(b_start_col) {
            *cell = ('█', fallback_color);
        }
    }

    // 4. Tail styling after last turn (blocked hatch / merge-wait / queued / idle)
    if !row.is_integration_branch
        && b_end_col > last_turn_end_col
        && app.active_turn_for_build(&b.id).is_none()
    {
        let (tail_ch, tail_color) = match b.status.as_str() {
            "blocked" => ('▒', Color::Red),
            "ready_to_merge" => ('░', Color::Yellow),
            "active" if app.queued_build_ids.contains(&b.id) => ('░', Color::Cyan),
            "active" => ('░', Color::DarkGray),
            _ => ('·', Color::DarkGray),
        };
        for cell in cells.iter_mut().take(b_end_col).skip(last_turn_end_col) {
            *cell = (tail_ch, tail_color);
        }
    }

    // 5. Child-landing diamonds (`◆`) on integration branches
    if row.is_integration_branch {
        for ts in &row.landed_timestamps {
            if let Some(dt) = parse_rfc3339_utc(ts)
                && dt >= axis_start
                && dt <= axis_end
            {
                let col = map_col(dt).clamp(0, (bar_w - 1) as isize) as usize;
                cells[col] = ('◆', Color::Green);
            }
        }
    }

    // 6. Left-overflow marker if the build started before the visible wall-clock window
    if build_start < axis_start && !cells.is_empty() {
        cells[0] = ('◀', Color::DarkGray);
    }

    // Run-length compress adjacent cells of the same color into compact Spans
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut cur_text = String::new();
    let mut cur_color: Option<Color> = None;

    for (ch, color) in cells {
        if cur_color == Some(color) {
            cur_text.push(ch);
        } else {
            if let Some(prev_color) = cur_color {
                let mut st = Style::default().fg(prev_color);
                if let Some(bg) = row_bg {
                    st = st.bg(bg);
                }
                spans.push(Span::styled(std::mem::take(&mut cur_text), st));
            }
            cur_color = Some(color);
            cur_text.push(ch);
        }
    }
    if let Some(prev_color) = cur_color {
        let mut st = Style::default().fg(prev_color);
        if let Some(bg) = row_bg {
            st = st.bg(bg);
        }
        spans.push(Span::styled(cur_text, st));
    }

    spans
}

fn render_director_section(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    let (briefing_area, chat_col_area) = if area.width >= SIDE_BY_SIDE_MIN_WIDTH {
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
            .split(area);
        (split[0], split[1])
    } else {
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
            .split(area);
        (split[0], split[1])
    };

    render_briefing_pane(frame, briefing_area, app, hits);
    render_director_chat_column(frame, chat_col_area, app, hits);
}

fn render_director_chat_column(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    // Split the @director column into Chat (top) + auto-expanding Input (bottom), exact same width.
    let input_h = compute_director_input_height(app, area);
    let chat_split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(input_h)])
        .split(area);

    render_director_chat_pane(frame, chat_split[0], app, hits);
    render_director_input(frame, chat_split[1], app, hits);
}

fn render_briefing_pane(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    hits.briefing_pane = Some(area);
    let focused = !app.feeds_open && app.focus == FocusPane::Briefing;
    let focus_marker = if focused { "[*] " } else { "" };
    let zoom_tag = if app.zoom == ZoomPane::Briefing {
        " · ZOOM"
    } else {
        ""
    };
    let updated_tag = app
        .director_last_seen_at
        .as_deref()
        .map(|ts| format!(" · updated {}", format_hhmm(ts)))
        .unwrap_or_default();
    let title = format!("{focus_marker}Briefing{updated_tag}{zoom_tag}");
    let pad = if area.height >= 10 {
        Padding::new(1, 1, 1, 0)
    } else {
        Padding::horizontal(1)
    };
    let pane_hints = if focused && app.briefing_max_scroll > 0 {
        "↑/↓ scroll"
    } else {
        ""
    };
    let block = with_pane_hints(pane_block(title, focused), pane_hints).padding(pad);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 4 || inner.height < 1 {
        return;
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    match app.director_briefing.as_deref().map(str::trim) {
        Some(text) if !text.is_empty() => {
            let mut in_needs_input = false;
            for raw_line in text.lines() {
                let trimmed = raw_line.trim();
                if trimmed.is_empty() {
                    lines.push(Line::from(""));
                    continue;
                }
                let upper = trimmed.to_ascii_uppercase();
                if upper.starts_with("NEEDS YOUR INPUT") || upper.starts_with("NEEDS INPUT") {
                    in_needs_input = true;
                    lines.push(Line::from(Span::styled(
                        trimmed.to_string(),
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                    )));
                } else if upper == "FYI" || upper.starts_with("FYI:") || upper.starts_with("FYI ") {
                    in_needs_input = false;
                    lines.push(Line::from(Span::styled(
                        trimmed.to_string(),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )));
                } else if in_needs_input && let Some((num, rest)) = split_numbered_item(trimmed) {
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("  {num} "),
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(rest.to_string(), Style::default().fg(Color::White)),
                    ]));
                } else if let Some(rest) = trimmed
                    .strip_prefix("• ")
                    .or_else(|| trimmed.strip_prefix("- "))
                    .or_else(|| trimmed.strip_prefix("* "))
                {
                    lines.push(Line::from(vec![
                        Span::styled("  • ", Style::default().fg(Color::DarkGray)),
                        Span::styled(rest.to_string(), Style::default().fg(Color::Gray)),
                    ]));
                } else {
                    let color = if in_needs_input {
                        Color::White
                    } else {
                        Color::Gray
                    };
                    lines.push(Line::from(Span::styled(
                        format!("  {trimmed}"),
                        Style::default().fg(color),
                    )));
                }
            }
        }
        _ => {
            lines.push(Line::from(Span::styled(
                "Nothing needs your input.",
                Style::default().fg(Color::Green),
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "The Director maintains this briefing with open questions and FYIs.",
                Style::default().fg(Color::DarkGray),
            )));
        }
    }

    hits.briefing_max_scroll =
        render_scrollable_lines(frame, inner, lines, app.briefing_scroll, false);
}

fn split_numbered_item(line: &str) -> Option<(&str, &str)> {
    let dot_idx = line.find(". ")?;
    let prefix = &line[..dot_idx];
    if !prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_digit()) {
        Some((&line[..=dot_idx], line[dot_idx + 2..].trim_start()))
    } else {
        None
    }
}

fn render_director_chat_pane(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    hits.director_chat_pane = Some(area);
    let focused = !app.feeds_open && app.focus == FocusPane::DirectorChat;
    let focus_marker = if focused { "[*] " } else { "" };
    let presence = if app.director_active {
        "● working".to_string()
    } else if let Some(ts) = &app.director_last_seen_at {
        format!("○ idle · last seen {}", format_hhmm(ts))
    } else {
        "○ idle".to_string()
    };
    let zoom_tag = if app.zoom == ZoomPane::DirectorChat {
        " · ZOOM"
    } else {
        ""
    };
    let title = format!("{focus_marker}@director ({presence}){zoom_tag}");
    let pad = if area.height >= 10 {
        Padding::new(1, 1, 1, 0)
    } else {
        Padding::horizontal(1)
    };
    let pane_hints = if focused && app.director_chat_max_scroll > 0 {
        "↑/↓ scroll · G bottom"
    } else {
        ""
    };
    let block = with_pane_hints(pane_block(title, focused), pane_hints).padding(pad);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 4 || inner.height < 1 {
        return;
    }

    let lines = render_message_lines(&app.director_messages);
    hits.director_chat_max_scroll = render_scrollable_lines(
        frame,
        inner,
        lines,
        app.director_chat_scroll,
        app.director_chat_follow_bottom,
    );
}

fn render_message_lines(messages: &[Message]) -> Vec<Line<'static>> {
    if messages.is_empty() {
        return vec![Line::from(Span::styled(
            "(no messages)",
            Style::default().fg(Color::DarkGray),
        ))];
    }

    let mut lines = Vec::new();
    for (idx, m) in messages.iter().enumerate() {
        if idx > 0 {
            lines.push(Line::from(""));
        }
        let ts = format_hhmm(&m.created_at);
        let is_reply = m.thread_id.is_some();
        let prefix = if is_reply { "  ↳ " } else { "" };

        let mut header_spans = vec![
            Span::styled(
                format!("{prefix}{ts} "),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                m.author.clone(),
                Style::default()
                    .fg(author_color(&m.author))
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if let Some(tid) = m.thread_id {
            header_spans.push(Span::styled(
                format!(" re #{tid}"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        for att in &m.attachments {
            let short_ref = truncate_ellipsis(&att.reference, 18);
            header_spans.push(Span::raw(" "));
            header_spans.push(Span::styled(
                format!("[{}:{short_ref}]", att.kind),
                Style::default().fg(Color::Cyan),
            ));
        }
        lines.push(Line::from(header_spans));

        let body_indent = if is_reply { "      " } else { "  " };
        for body_line in m.body.lines() {
            lines.push(Line::from(format!("{body_indent}{body_line}")));
        }
    }
    lines
}

fn render_feeds_screen(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    if area.width < 20 || area.height < 4 {
        return;
    }

    let sidebar_w = ((area.width as u32 * 26) / 100).clamp(24, 36) as u16;
    let sidebar_w = sidebar_w.min(area.width.saturating_sub(20).max(16));

    let split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(sidebar_w), Constraint::Min(14)])
        .split(area);

    render_feed_sidebar(frame, split[0], app, hits);
    render_feed_view(frame, split[1], app, hits);
}

fn render_feed_sidebar(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    hits.modal_sidebar = Some(area);
    let focused = app.feed_modal_focus == FeedModalFocus::List;
    let channels = app.visible_channels();
    let agents = app.visible_agents();
    let focus_marker = if focused { "[*] " } else { "" };
    let title = format!(
        "{focus_marker}Feeds ({}# · {}@)",
        channels.len(),
        agents.len()
    );
    let pane_hints = if focused { "↑/↓ select" } else { "" };
    let block = with_pane_hints(pane_block(title, focused), pane_hints);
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
        let now = Utc::now();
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

            let right_tag = if *running {
                format!(" {}", format_elapsed(&turn.started_at, now))
            } else {
                " done".to_string()
            };
            let right_w = right_tag.chars().count();
            let name_budget = inner_w.saturating_sub(4 + right_w).max(4);
            let raw_actor = format!("@{}", turn.actor);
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

    frame.render_widget(Paragraph::new(lines).scroll((scroll_y, 0)), inner);
}

fn render_feed_view(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    hits.modal_view = Some(area);
    let focused = app.feed_modal_focus == FeedModalFocus::View;
    let focus_marker = if focused { "[*] " } else { "" };

    match &app.selected_feed {
        FeedLoadTarget::Channel(cid) => {
            let label = format!("{focus_marker}#{cid}");
            let pane_hints = if focused && app.feed_max_scroll > 0 {
                "↑/↓ scroll · G bottom"
            } else {
                ""
            };
            let block = with_pane_hints(pane_block(label, focused), pane_hints)
                .padding(Padding::horizontal(1));
            let inner = block.inner(area);
            frame.render_widget(block, area);

            if inner.width < 4 || inner.height < 1 {
                return;
            }

            let mut lines: Vec<Line> = Vec::new();
            if let Some(pinned) = &app.loaded_channel_pinned_summary
                && cid != "general"
            {
                lines.push(Line::from(vec![
                    Span::styled(
                        "Pinned: ",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(pinned.clone(), Style::default().fg(Color::Gray)),
                ]));
                lines.push(Line::from(Span::styled(
                    "─".repeat(inner.width as usize),
                    Style::default().fg(Color::DarkGray),
                )));
            }

            lines.extend(render_message_lines(&app.loaded_channel_messages));
            hits.modal_view_max_scroll = render_scrollable_lines(
                frame,
                inner,
                lines,
                app.feed_scroll,
                app.feed_follow_bottom,
            );
        }
        FeedLoadTarget::Agent(turn_id) => {
            let now = Utc::now();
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
                let title = format!("{focus_marker}@{} [{state} · {mode_str}]", turn.actor);
                let tok = turn
                    .total_tokens
                    .map(|t| format!(" · tokens: {t}"))
                    .unwrap_or_default();
                let meta = format!(
                    "runner: {} · model: {}{tok}",
                    turn.runner,
                    turn.model.as_deref().unwrap_or("default"),
                );
                (title, meta)
            } else {
                (
                    format!("{focus_marker}@agent ({turn_id})"),
                    "turn transcript unavailable".to_string(),
                )
            };

            let raw_hint = if app.agent_raw_mode {
                "r parsed"
            } else {
                "r raw"
            };
            let pane_hints = if focused && app.feed_max_scroll > 0 {
                format!("↑/↓ scroll · G bottom · {raw_hint}")
            } else {
                raw_hint.to_string()
            };
            let block = with_pane_hints(pane_block(title, focused), &pane_hints)
                .padding(Padding::horizontal(1));
            let inner = block.inner(area);
            frame.render_widget(block, area);

            if inner.width < 4 || inner.height < 1 {
                return;
            }

            let mut lines: Vec<Line> = vec![
                Line::from(Span::styled(
                    meta_line,
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(Span::styled(
                    "─".repeat(inner.width as usize),
                    Style::default().fg(Color::DarkGray),
                )),
            ];

            if app.agent_raw_mode {
                if app.loaded_agent_raw_lines.is_empty() {
                    lines.push(Line::from(Span::styled(
                        "(no raw transcript output yet)",
                        Style::default().fg(Color::DarkGray),
                    )));
                } else {
                    for raw in &app.loaded_agent_raw_lines {
                        lines.push(Line::from(Span::styled(
                            raw.clone(),
                            Style::default().fg(Color::Gray),
                        )));
                    }
                }
            } else if app.loaded_agent_events.is_empty() {
                lines.push(Line::from(Span::styled(
                    "(waiting for live stream events...)",
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                for ev in &app.loaded_agent_events {
                    lines.push(format_stream_event_line(ev));
                }
            }

            hits.modal_view_max_scroll = render_scrollable_lines(
                frame,
                inner,
                lines,
                app.feed_scroll,
                app.feed_follow_bottom,
            );
        }
    }
}

fn render_scrollable_lines(
    frame: &mut Frame,
    area: Rect,
    lines: Vec<Line<'static>>,
    manual_scroll: u16,
    follow_bottom: bool,
) -> u16 {
    // Estimate wrapped line count so `follow_bottom` pins neatly to the latest output.
    let width = area.width.max(1) as usize;
    let total_visual_lines: usize = lines
        .iter()
        .map(|l| {
            let len: usize = l.spans.iter().map(|s| s.content.chars().count()).sum();
            len.max(1).div_ceil(width)
        })
        .sum();
    let max_scroll = total_visual_lines.saturating_sub(area.height as usize) as u16;
    let scroll_y = if follow_bottom {
        max_scroll
    } else {
        manual_scroll.min(max_scroll)
    };

    let para = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((scroll_y, 0));
    frame.render_widget(para, area);
    max_scroll
}

/// Computes the dynamic height of the `@director` input box inside its column:
/// 1 content line (3 rows with borders) by default, expanding cleanly as text word-wraps
/// or includes newlines up to a generous cap (~60% of the chat column, max 14 rows / 12 lines).
fn compute_director_input_height(app: &App, col_area: Rect) -> u16 {
    if col_area.height < 6 {
        return 1;
    }
    let text_w = director_input_text_width(col_area.width);
    let content_lines = if app.composer.is_empty() {
        1
    } else {
        app.composer.wrap_lines(text_w).len().max(1)
    };
    let desired = (content_lines as u16).saturating_add(2); // +2 for top/bottom borders
    let generous_cap = ((col_area.height as u32 * 60) / 100).clamp(5, 14) as u16;
    let max_h = generous_cap.min(col_area.height.saturating_sub(3).max(3));
    desired.clamp(3, max_h)
}

fn director_input_text_width(box_width: u16) -> usize {
    // Subtract 2 border cols + 2 horizontal padding cols + 2 prefix cols (`> ` / `  `) + 1 trailing cursor col
    (box_width as usize).saturating_sub(7).max(8)
}

fn render_director_input(frame: &mut Frame, area: Rect, app: &App, hits: &mut HitRegions) {
    hits.director_input_pane = Some(area);
    let focused = !app.feeds_open && app.focus == FocusPane::DirectorInput;
    let is_compact = area.height < 3;

    if is_compact {
        let prompt_text = if app.composer.is_empty() {
            "Type a message...".to_string()
        } else {
            truncate_one_line(app.composer.text(), area.width.saturating_sub(14) as usize)
        };
        let line = Line::from(vec![
            Span::styled(
                "@director ",
                Style::default()
                    .fg(if focused { Color::Cyan } else { Color::Yellow })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("> ", Style::default().fg(Color::DarkGray)),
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
        return;
    }

    let title = if focused {
        "[*] Message @director".to_string()
    } else if !app.composer.is_empty() {
        "Message @director (draft)".to_string()
    } else {
        "Message @director".to_string()
    };
    let block = pane_block(title, focused).padding(Padding::horizontal(1));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 4 || inner.height < 1 {
        return;
    }

    let text_w = director_input_text_width(area.width);
    let visual_lines = app.composer.wrap_lines(text_w);
    let (cursor_row, cursor_col) = app.composer.cursor_visual_pos(&visual_lines);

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

    let lines: Vec<Line<'static>> = if app.composer.is_empty() && !focused {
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

    hits.composer_geometry = Some(ComposerGeometry {
        inner_rect: inner,
        text_width: text_w,
        prefix_width: 2,
        scroll_y,
        visual_lines,
    });
}

fn render_footer(frame: &mut Frame, area: Rect, app: &App) {
    let hints = if app.feeds_open {
        "Tab: pane  Esc/f: builds  q: quit"
    } else if app.focus == FocusPane::DirectorInput {
        "Enter: send  Shift+Enter: newline  Esc: done  Ctrl-U: clear  Ctrl-C: quit"
    } else if app.zoom != ZoomPane::None {
        "Tab: pane  i: @director  f: feeds  z/Esc: unzoom  q: quit"
    } else {
        "Tab: pane  i: @director  f: feeds  z: zoom  q: quit"
    };

    let status = if app.supervisor_stopped {
        Some((" [SUPERVISOR STOPPED]".to_string(), Color::Red))
    } else if let Some(err) = &app.last_error {
        Some((format!(" | err: {err}"), Color::Red))
    } else if let Some(notice) = &app.status_notice {
        Some((format!(" | {notice}"), Color::Green))
    } else {
        app.supervisor_logs
            .last()
            .map(|l| (format!(" | {}", l.message), Color::DarkGray))
    };

    let mut spans = vec![Span::styled(hints, Style::default().fg(Color::DarkGray))];
    if let Some((text, color)) = status {
        spans.push(Span::styled(text, Style::default().fg(color)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn author_color(author: &str) -> Color {
    if author == "director" {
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

fn format_stream_event_line(ev: &TurnStreamEvent) -> Line<'static> {
    match ev {
        TurnStreamEvent::Init { runner, model, .. } => Line::from(vec![
            Span::styled("[init] ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("runner={runner} model={}", model.as_deref().unwrap_or("-")),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        TurnStreamEvent::Thinking { text } => Line::from(vec![
            Span::styled("[think] ", Style::default().fg(Color::Magenta)),
            Span::styled(
                truncate_one_line(text, 140),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ),
        ]),
        TurnStreamEvent::Text { text, .. } => Line::from(vec![
            Span::styled("[text] ", Style::default().fg(Color::Cyan)),
            Span::styled(
                truncate_one_line(text, 160),
                Style::default().fg(Color::White),
            ),
        ]),
        TurnStreamEvent::ToolCall { name, summary, .. } => {
            let desc = summary.as_deref().unwrap_or("");
            let body = if desc.is_empty() {
                name.clone()
            } else {
                format!("{name}: {}", truncate_one_line(desc, 110))
            };
            Line::from(vec![
                Span::styled("[tool] ", Style::default().fg(Color::Blue)),
                Span::styled(body, Style::default().fg(Color::Gray)),
            ])
        }
        TurnStreamEvent::ToolResult {
            name,
            is_error,
            duration_ms,
            output,
            ..
        } => {
            let (tag, color) = if *is_error {
                ("[err] ", Color::Red)
            } else {
                ("[ok] ", Color::Green)
            };
            let dur = duration_ms.map(|d| format!(" {d}ms")).unwrap_or_default();
            let out = output
                .as_deref()
                .map(|o| format!(" — {}", truncate_one_line(o, 100)))
                .unwrap_or_default();
            Line::from(vec![
                Span::styled(tag, Style::default().fg(color)),
                Span::styled(
                    format!("{}{dur}{out}", name.as_deref().unwrap_or("tool")),
                    Style::default().fg(Color::Gray),
                ),
            ])
        }
        TurnStreamEvent::Usage { usage, final_total } => {
            let tag = if *final_total {
                "[usage:final] "
            } else {
                "[usage] "
            };
            Line::from(vec![
                Span::styled(tag, Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!(
                        "in={} out={} total={}",
                        usage.input_tokens.unwrap_or(0),
                        usage.output_tokens.unwrap_or(0),
                        usage.total_tokens.unwrap_or(0)
                    ),
                    Style::default().fg(Color::DarkGray),
                ),
            ])
        }
        TurnStreamEvent::Result {
            status,
            is_error,
            duration_ms,
            ..
        } => {
            let st = status
                .as_deref()
                .unwrap_or(if *is_error { "error" } else { "ok" });
            let dur = duration_ms.map(|d| format!(" ({d}ms)")).unwrap_or_default();
            Line::from(vec![
                Span::styled(
                    "[result] ",
                    Style::default()
                        .fg(if *is_error { Color::Red } else { Color::Green })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("{st}{dur}"), Style::default().fg(Color::White)),
            ])
        }
        TurnStreamEvent::Stderr { text } => Line::from(vec![
            Span::styled("[stderr] ", Style::default().fg(Color::Red)),
            Span::styled(
                truncate_one_line(text, 120),
                Style::default().fg(Color::Red),
            ),
        ]),
        TurnStreamEvent::Raw { text } => Line::from(Span::styled(
            truncate_one_line(text, 140),
            Style::default().fg(Color::DarkGray),
        )),
    }
}

fn format_hhmm(rfc3339: &str) -> String {
    parse_rfc3339_utc(rfc3339)
        .map(|dt| dt.with_timezone(&Local).format("%H:%M").to_string())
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
