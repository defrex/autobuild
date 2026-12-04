//! Pure `ratatui` rendering function shared by `CrosstermBackend` and `TestBackend`.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};

use crate::stream::TurnStreamEvent;

use super::app::{App, DetailTarget, FocusPane};

pub fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();
    if area.width < 4 || area.height < 4 {
        return;
    }

    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);

    render_header(frame, vertical[0], app);
    render_body(frame, vertical[1], app);
    render_footer(frame, vertical[2], app);
}

fn render_header(frame: &mut Frame, area: Rect, app: &App) {
    let active_builds = app
        .builds
        .iter()
        .filter(|b| !matches!(b.status.as_str(), "merged" | "aborted"))
        .count();
    let total_builds = app.builds.len();
    let running_turns = app.active_turn_runs.len();

    let mut badges = String::new();
    if let Some(fixture) = &app.fixture_label {
        badges.push_str(&format!(" [FIXTURE: {fixture}]"));
    }
    if let Some(url) = &app.web_url {
        badges.push_str(&format!(" [Web: {url}]"));
    }

    let repo_label = if app.repo_name.is_empty() {
        "autobuild".to_string()
    } else {
        truncate_one_line(&app.repo_name, 28)
    };
    let branch_label = if app.base_branch.is_empty() {
        "main".to_string()
    } else {
        app.base_branch.clone()
    };
    let mode_label = if app.director_mode.is_empty() {
        "interactive".to_string()
    } else {
        app.director_mode.clone()
    };

    let line1 = Line::from(vec![
        Span::styled(
            "Autobuild 2.0",
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(badges, Style::default().fg(Color::Yellow)),
        Span::raw(format!(
            " | {repo_label} ({branch_label}) | director:{mode_label}"
        )),
    ]);

    let open_tickets = app
        .tickets
        .iter()
        .filter(|t| !matches!(t.status.as_str(), "done" | "closed"))
        .count();
    let unread_total: i64 = app.channels.iter().map(|c| c.unread_count).sum();
    let line2 = Line::from(Span::styled(
        format!(
            "builds:{active_builds}/{total_builds} | running:{running_turns} | wakes:{} | tickets:{open_tickets} | unread:{unread_total} | focus:{:?}",
            app.pending_wake_count, app.focus
        ),
        Style::default().fg(Color::DarkGray),
    ));

    let header = Paragraph::new(vec![line1, line2]);
    frame.render_widget(header, area);
}

fn render_body(frame: &mut Frame, area: Rect, app: &App) {
    let sidebar_width = ((area.width as u32 * 34) / 100).clamp(24, 46) as u16;
    let sidebar_width = sidebar_width.min(area.width.saturating_sub(20).max(16));

    let horizontal = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(sidebar_width), Constraint::Min(10)])
        .split(area);

    let sidebar = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
        .split(horizontal[0]);

    render_builds_pane(frame, sidebar[0], app);
    render_channels_pane(frame, sidebar[1], app);
    render_detail_pane(frame, horizontal[1], app);
}

fn pane_block(title: &str, focused: bool) -> Block<'static> {
    let label = if focused {
        format!(" [*] {title} ")
    } else {
        format!(" {title} ")
    };
    let border_style = if focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    Block::default()
        .title(label)
        .borders(Borders::ALL)
        .border_style(border_style)
}

fn render_builds_pane(frame: &mut Frame, area: Rect, app: &App) {
    let focused = app.focus == FocusPane::Builds;
    let block = pane_block(&format!("Builds ({})", app.builds.len()), focused);

    if app.builds.is_empty() {
        let empty = Paragraph::new("(no builds)")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem> = app
        .builds
        .iter()
        .map(|b| {
            let status_tag = if b.status == "active" {
                b.stage.as_str()
            } else {
                b.status.as_str()
            };
            let vfy = match b.verify_status.as_str() {
                "passed" => "vfy:ok",
                "failed" => "vfy:fail",
                "dirty" => "vfy:dirty",
                _ => "vfy:-",
            };
            let line = format!(
                "{} [{}] {} {}/{}",
                b.slug, status_tag, vfy, b.turns_used, b.turns_budget
            );
            ListItem::new(line)
        })
        .collect();

    let list = List::new(items)
        .block(block)
        .highlight_symbol("> ")
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    let mut state = ListState::default();
    state.select(Some(app.selected_build.min(app.builds.len() - 1)));
    frame.render_stateful_widget(list, area, &mut state);
}

fn render_channels_pane(frame: &mut Frame, area: Rect, app: &App) {
    let focused = app.focus == FocusPane::Channels;
    let block = pane_block(&format!("Channels ({})", app.channels.len()), focused);

    if app.channels.is_empty() {
        let empty = Paragraph::new("(no channels)")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem> = app
        .channels
        .iter()
        .map(|c| {
            let unread = if c.unread_count > 0 {
                format!(" ({})", c.unread_count)
            } else {
                String::new()
            };
            let attn = if c.attention { " [!]" } else { "" };
            ListItem::new(format!("#{}{}{}", c.id, unread, attn))
        })
        .collect();

    let list = List::new(items)
        .block(block)
        .highlight_symbol("> ")
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    let mut state = ListState::default();
    state.select(Some(app.selected_channel.min(app.channels.len() - 1)));
    frame.render_stateful_widget(list, area, &mut state);
}

fn render_detail_pane(frame: &mut Frame, area: Rect, app: &App) {
    let focused = app.focus == FocusPane::Detail;
    let title = match &app.detail_target {
        Some(DetailTarget::Build(slug)) => format!("Build: {slug}"),
        Some(DetailTarget::Channel(cid)) => format!("Channel: #{cid}"),
        None => "Detail".to_string(),
    };
    let block = pane_block(&title, focused);

    let mut lines: Vec<Line> = Vec::new();

    if let Some(detail) = &app.selected_build_detail {
        let b = &detail.build;
        lines.push(Line::from(vec![
            Span::styled("Status: ", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(format!(
                "{} | Stage: {} | Verify: {} | Turns: {}/{}",
                b.status, b.stage, b.verify_status, b.turns_used, b.turns_budget
            )),
        ]));
        if let Some(tel) = app.build_telemetry.get(&b.id) {
            let tok_str = tel
                .total_tokens
                .map(|t| format!(" | Tokens: {t}"))
                .unwrap_or_default();
            lines.push(Line::from(format!(
                "Branch: {} -> {} | Runs: {} ({:.1}s){}",
                b.branch,
                b.target_branch,
                tel.turn_count,
                tel.total_duration_ms as f64 / 1000.0,
                tok_str
            )));
        } else {
            lines.push(Line::from(format!(
                "Branch: {} -> {}",
                b.branch, b.target_branch
            )));
        }
        if !b.summary.is_empty() {
            lines.push(Line::from(format!("Summary: {}", b.summary)));
        }
        if let Some(reason) = &b.blocked_reason {
            lines.push(Line::from(Span::styled(
                format!("BLOCKED: {reason}"),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )));
        }
        if let Some(rcpt) = &detail.latest_receipt {
            let sha = &rcpt.commit_sha[..rcpt.commit_sha.len().min(10)];
            lines.push(Line::from(format!(
                "Receipt: {} (commit {sha}, clean={}, passed={})",
                rcpt.id, rcpt.clean, rcpt.passed
            )));
        }
        if !detail.specialist_jobs.is_empty() {
            let jobs_summary: Vec<String> = detail
                .specialist_jobs
                .iter()
                .rev()
                .take(3)
                .map(|j| format!("{}[{}]", j.role, j.status))
                .collect();
            lines.push(Line::from(format!("Jobs: {}", jobs_summary.join(", "))));
        }
        lines.push(Line::from(""));
    }

    if let Some(pinned) = &app.selected_channel_pinned_summary {
        lines.push(Line::from(vec![
            Span::styled("Pinned: ", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(pinned.clone()),
        ]));
        lines.push(Line::from(""));
    }

    if let Some(turn) = &app.tailed_turn {
        let matches_view = match &app.selected_build_detail {
            Some(detail) => turn.build_id.as_deref() == Some(detail.build.id.as_str()),
            None => true,
        };
        if matches_view {
            lines.push(Line::from(Span::styled(
                format!(
                    "--- Live Turn: {} ({} / {}) ---",
                    turn.actor,
                    turn.runner,
                    turn.model.as_deref().unwrap_or("default")
                ),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )));
            if app.live_events.is_empty() {
                lines.push(Line::from("  (waiting for live stream events...)"));
            } else {
                let start = app.live_events.len().saturating_sub(6);
                for ev in &app.live_events[start..] {
                    lines.push(Line::from(format!("  {}", format_stream_event(ev))));
                }
            }
            lines.push(Line::from(""));
        }
    }

    if let Some(cid) = &app.selected_channel_id {
        lines.push(Line::from(Span::styled(
            format!("--- Messages (#{cid}) ---"),
            Style::default().add_modifier(Modifier::BOLD),
        )));
    }

    if app.selected_channel_messages.is_empty() {
        lines.push(Line::from(Span::styled(
            "(no messages)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for m in &app.selected_channel_messages {
            let thread_tag = m
                .thread_id
                .map(|tid| format!(" [re #{tid}]"))
                .unwrap_or_default();
            let att_tag = if m.attachments.is_empty() {
                String::new()
            } else {
                let refs: Vec<String> = m
                    .attachments
                    .iter()
                    .map(|a| format!("{}:{}", a.kind, a.reference))
                    .collect();
                format!(" [{}]", refs.join(", "))
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("[#{}] {}", m.id, m.author),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!("{thread_tag}{att_tag}")),
            ]));
            for body_line in m.body.lines() {
                lines.push(Line::from(format!("  {body_line}")));
            }
        }
    }

    let detail = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((app.detail_scroll, 0));
    frame.render_widget(detail, area);
}

fn render_footer(frame: &mut Frame, area: Rect, app: &App) {
    let hints = "j/k: nav  Tab: focus  Enter: detail  q/Ctrl-C: quit";
    let status = if app.supervisor_stopped {
        " | [SUPERVISOR STOPPED]".to_string()
    } else if let Some(err) = &app.last_error {
        format!(" | err: {err}")
    } else if let Some(last_log) = app.supervisor_logs.last() {
        format!(" | {}", last_log.message)
    } else {
        String::new()
    };

    let footer = Paragraph::new(Line::from(format!("{hints}{status}")))
        .style(Style::default().fg(Color::DarkGray));
    frame.render_widget(footer, area);
}

fn format_stream_event(ev: &TurnStreamEvent) -> String {
    match ev {
        TurnStreamEvent::Init { runner, model, .. } => {
            format!(
                "[init] runner={runner} model={}",
                model.as_deref().unwrap_or("-")
            )
        }
        TurnStreamEvent::Thinking { text } => format!("[thinking] {}", truncate_one_line(text, 90)),
        TurnStreamEvent::Text { text, .. } => format!("[text] {}", truncate_one_line(text, 90)),
        TurnStreamEvent::ToolCall { name, summary, .. } => {
            let desc = summary.as_deref().unwrap_or("");
            if desc.is_empty() {
                format!("[tool] {name}")
            } else {
                format!("[tool] {name}: {}", truncate_one_line(desc, 75))
            }
        }
        TurnStreamEvent::ToolResult {
            name,
            is_error,
            duration_ms,
            output,
            ..
        } => {
            let status = if *is_error { "ERR" } else { "ok" };
            let dur = duration_ms.map(|d| format!(" {d}ms")).unwrap_or_default();
            let out = output
                .as_deref()
                .map(|o| format!(" — {}", truncate_one_line(o, 60)))
                .unwrap_or_default();
            format!(
                "[tool:{status}] {}{dur}{out}",
                name.as_deref().unwrap_or("tool")
            )
        }
        TurnStreamEvent::Usage { usage, final_total } => {
            let tag = if *final_total { "usage:final" } else { "usage" };
            format!(
                "[{tag}] in={} out={} total={}",
                usage.input_tokens.unwrap_or(0),
                usage.output_tokens.unwrap_or(0),
                usage.total_tokens.unwrap_or(0)
            )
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
            format!("[result] {st}{dur}")
        }
        TurnStreamEvent::Stderr { text } => format!("[stderr] {}", truncate_one_line(text, 85)),
        TurnStreamEvent::Raw { text } => truncate_one_line(text, 95),
    }
}

fn truncate_one_line(input: &str, max_chars: usize) -> String {
    let single = input.lines().next().unwrap_or("").trim();
    let count = single.chars().count();
    if count <= max_chars {
        single.to_string()
    } else {
        let mut out: String = single.chars().take(max_chars.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}
