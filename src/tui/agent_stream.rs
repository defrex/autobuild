//! Parsed `@agent` live stream rendering (interface.md §2 "Live `@agent` streams").

use std::collections::HashMap;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::board::TurnUsage;
use crate::stream::{TurnStreamEvent, derive_tool_summary, str_head, str_tail};

use super::data::sanitize_log_line;
use super::markdown::{
    LinkedLines, MarkdownOptions, TaggedSpan, render_markdown_linked, wrap_tagged_impl,
};
use super::selection::{BlockKey, RowJoin, RowMeta};

/// Rows of a `Thinking` block (its newest rows are kept).
const THINK_TAIL_ROWS: usize = 12;
/// Rows of a failed `Result`'s error text.
const RESULT_ERROR_TAIL_ROWS: usize = 6;
/// Rows of a `Stderr` block.
const STDERR_TAIL_ROWS: usize = 8;
/// Rows of a `Raw` block.
const RAW_HEAD_ROWS: usize = 6;
/// Bytes of any one source string looked at per frame.
const SOURCE_SLICE_BYTES: usize = 16 * 1024;
/// Hanging indent of result errors.
const BODY_INDENT: usize = 4;
/// Hanging indent of `Raw` continuation rows.
const RAW_CONT_INDENT: usize = 2;

type Row = (Line<'static>, RowMeta);

/// Renders the parsed live stream window: `events[i]` is event `base + i` of transcript epoch
/// `epoch`, and all of its rows share `BlockKey::Event(epoch, base + i)`.
pub(crate) fn render_agent_events(
    events: &[TurnStreamEvent],
    base: u64,
    epoch: u32,
    width: usize,
    display_tz: chrono_tz::Tz,
) -> LinkedLines {
    let width = width.max(1);
    // Keep the row at the call's position, even for parallel calls completing out of order.
    let mut pending = HashMap::new();
    let mut results = vec![None; events.len()];
    let mut paired = vec![false; events.len()];
    for (i, ev) in events.iter().enumerate() {
        match ev {
            TurnStreamEvent::ToolCall {
                call_id: Some(id), ..
            } if !id.is_empty() => {
                pending.insert(id, i);
            }
            TurnStreamEvent::ToolResult {
                call_id: Some(id), ..
            } => {
                if let Some(call) = pending.remove(id) {
                    results[call] = Some(ev);
                    paired[i] = true;
                }
            }
            _ => {}
        }
    }

    let mut out = LinkedLines::default();
    let mut after_text = false;
    for (i, ev) in events.iter().enumerate() {
        if paired[i] {
            continue;
        }
        let block = BlockKey::Event(epoch, base + i as u64).id();
        let is_text = matches!(ev, TurnStreamEvent::Text { .. });
        let mut part = LinkedLines::default();
        if let TurnStreamEvent::Text { text, .. } = ev {
            let tail = str_tail(text, SOURCE_SLICE_BYTES);
            if tail.len() < text.len() {
                let (line, meta) = marker_row(None, 0, "… earlier output truncated", width);
                part.push_line_meta(line, meta);
            }
            let body = tail
                .lines()
                .map(sanitize_log_line)
                .collect::<Vec<_>>()
                .join("\n");
            part.append(render_markdown_linked(
                &body,
                "",
                width,
                MarkdownOptions {
                    display_tz,
                    ..Default::default()
                },
            ));
        } else {
            for (line, meta) in render_event(ev, results[i], width) {
                part.push_line_meta(line, meta);
            }
        }
        if part.lines.is_empty() {
            continue;
        }
        if !out.lines.is_empty() && (is_text || after_text) {
            out.push_line_meta(
                Line::default(),
                RowMeta {
                    block: BlockKey::Gap((base + i as u64) as i64).id(),
                    ..RowMeta::decor()
                },
            );
        }
        out.append_block(part, block);
        after_text = is_text;
    }
    out
}

// Codex wraps shell commands in a login shell. Only strip a complete quoted wrapper.
fn shell_command(summary: &str) -> &str {
    for prefix in [
        "/usr/bin/bash -lc ",
        "/bin/bash -lc ",
        "bash -lc ",
        "/bin/zsh -lc ",
        "zsh -lc ",
    ] {
        if let Some(arg) = summary.strip_prefix(prefix)
            && let Some(quote @ ('\'' | '"')) = arg.chars().next()
            && let Some(inner) = arg[1..].strip_suffix(quote)
        {
            return inner;
        }
    }
    summary
}

fn tool_row(name: &str, summary: &str, result: Option<&TurnStreamEvent>, width: usize) -> Row {
    let mut suffix = String::new();
    let (icon, color) = if let Some(TurnStreamEvent::ToolResult {
        is_error,
        duration_ms,
        exit_code,
        ..
    }) = result
    {
        let failed = *is_error || exit_code.is_some_and(|c| c != 0);
        if let Some(code) = exit_code.filter(|c| *c != 0) {
            suffix.push_str(&format!(" · exit {code}"));
        }
        if let Some(ms) = duration_ms {
            suffix.push_str(&format!(" · {}", format_duration(*ms)));
        }
        if failed {
            ("✗", Color::Red)
        } else {
            ("✓", Color::Green)
        }
    } else {
        ("●", Color::Yellow)
    };

    let mut line = Line::from(Span::styled(icon, Style::default().fg(color)));
    let name = clean(name);
    let name = match name.as_str() {
        "command_execution" | "run_command" => "Run",
        "read_file" => "Read",
        "replace_file_content" | "multi_replace_file_content" | "file_change" => "Edit",
        "" => "tool",
        other => other,
    };
    let summary = match name {
        "Run" => shell_command(summary),
        "Read" => summary.strip_prefix("Read ").unwrap_or(summary),
        _ => summary,
    };
    let label = super::ui::truncate_display_width(&format!(" {name}"), width - 1);
    line.push_span(Span::styled(
        label,
        Style::default()
            .fg(Color::Gray)
            .add_modifier(Modifier::BOLD),
    ));
    let room = width.saturating_sub(line.width());
    let suffix = Span::raw(suffix);
    let suffix = if suffix.width() <= room {
        suffix
    } else {
        Span::default()
    };
    let available = room - suffix.width();
    let dim = Style::default().fg(Color::DarkGray);
    if available > 2 && !summary.is_empty() {
        let brief = super::ui::truncate_display_width(summary, available - 2);
        line.push_span(Span::styled(format!("  {brief}"), dim));
    }
    line.push_span(suffix.style(dim));
    (line, RowMeta::hard(0))
}

fn render_event(ev: &TurnStreamEvent, result: Option<&TurnStreamEvent>, width: usize) -> Vec<Row> {
    let dim = Style::default().fg(Color::DarkGray);
    match ev {
        // Runner and model are already in the pane metadata.
        TurnStreamEvent::Init { .. } => Vec::new(),
        TurnStreamEvent::Thinking { text, .. } => tagged_tail_block(
            tag("Thinking  ", dim),
            text,
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            THINK_TAIL_ROWS,
            width,
        ),
        TurnStreamEvent::Text { .. } => unreachable!("rendered as Markdown"),
        TurnStreamEvent::ToolCall {
            name,
            input,
            summary,
            ..
        } => {
            let summary = summary
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(clean)
                .or_else(|| derive_tool_summary(name, input.as_ref()).map(|s| clean(&s)))
                .unwrap_or_default();
            vec![tool_row(name, &summary, result, width)]
        }
        // A result can outlive its call in the bounded event window.
        TurnStreamEvent::ToolResult { name, .. } => vec![tool_row(
            name.as_deref().unwrap_or("tool"),
            "",
            Some(ev),
            width,
        )],
        TurnStreamEvent::Usage {
            final_total: false, ..
        } => Vec::new(),
        TurnStreamEvent::Usage {
            usage,
            final_total: true,
            ..
        } => header(
            tag("[usage] ", dim),
            vec![Span::styled(format_usage(usage), dim)],
            width,
            1,
        ),
        TurnStreamEvent::Result {
            status,
            text,
            duration_ms,
            is_error,
        } => {
            let st = status
                .as_deref()
                .map(clean)
                .unwrap_or_else(|| if *is_error { "error" } else { "ok" }.to_string());
            let dur = duration_ms
                .map(|d| format!(" ({})", format_duration(d)))
                .unwrap_or_default();
            let mut rows = header(
                tag(
                    "[result] ",
                    Style::default()
                        .fg(if *is_error { Color::Red } else { Color::Green })
                        .add_modifier(Modifier::BOLD),
                ),
                vec![Span::styled(
                    format!("{st}{dur}"),
                    Style::default().fg(Color::White),
                )],
                width,
                1,
            );
            // A success result repeats the streamed answer, so only errors show their text.
            if *is_error && let Some(text) = text.as_deref().filter(|t| !t.trim().is_empty()) {
                rows.extend(error_tail(text, width));
            }
            rows
        }
        TurnStreamEvent::Stderr { text } => tagged_tail_block(
            tag("[stderr] ", Style::default().fg(Color::Red)),
            text,
            Style::default().fg(Color::Red),
            STDERR_TAIL_ROWS,
            width,
        ),
        TurnStreamEvent::Raw { text } => {
            let src = source_lines(text, RAW_HEAD_ROWS, Cut::Head);
            let groups = src
                .lines
                .iter()
                .map(|l| {
                    wrap_rows(
                        vec![Span::styled(l.clone(), dim)],
                        0,
                        RAW_CONT_INDENT,
                        width,
                    )
                })
                .collect();
            let (mut rows, hidden) = head_rows(groups, RAW_HEAD_ROWS);
            if let Some(m) = marker_text(hidden.plus_lines(src.hidden), src.inexact, Cut::Head) {
                rows.push(marker_row(None, 0, &m, width));
            }
            rows
        }
    }
}

/// Which end of an over-long source is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cut {
    /// Keep the first rows; the marker follows them.
    Head,
    /// Keep the last rows; the marker precedes them.
    Tail,
}

/// A bounded, cleaned view of a source string.
#[derive(Debug, Default)]
struct Source {
    /// Sanitized lines with blank runs collapsed and blank edges trimmed.
    lines: Vec<String>,
    /// Lines dropped beyond the line budget (exact only when `!inexact`).
    hidden: usize,
    /// The byte slice cut the source, so `hidden` undercounts.
    inexact: bool,
}

/// Slices `text` to [`SOURCE_SLICE_BYTES`] at the kept end (dropping the partial line at the
/// cut), cleans its lines, collapses blank runs, then keeps at most `max_lines` of them at the
/// kept end. Each kept line yields at least one row, so `max_lines = row cap` loses nothing.
fn source_lines(text: &str, max_lines: usize, cut: Cut) -> Source {
    let mut slice = match cut {
        Cut::Head => str_head(text, SOURCE_SLICE_BYTES),
        Cut::Tail => str_tail(text, SOURCE_SLICE_BYTES),
    };
    let inexact = slice.len() < text.len();
    if inexact {
        // Drop the partial line at the cut, unless it is the only line there is.
        match cut {
            Cut::Head => {
                if let Some(pos) = slice.rfind('\n') {
                    slice = &slice[..pos];
                }
            }
            Cut::Tail => {
                if let Some(pos) = slice.find('\n') {
                    slice = &slice[pos + 1..];
                }
            }
        }
    }
    let mut lines: Vec<String> = Vec::new();
    for raw in slice.split('\n') {
        let line = sanitize_log_line(raw.strip_suffix('\r').unwrap_or(raw));
        let blank = line.trim().is_empty();
        if blank && lines.last().is_none_or(|l| l.is_empty()) {
            continue;
        }
        lines.push(if blank { String::new() } else { line });
    }
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let hidden = lines.len().saturating_sub(max_lines);
    match cut {
        Cut::Head => lines.truncate(max_lines),
        Cut::Tail => {
            lines.drain(..hidden);
        }
    }
    Source {
        lines,
        hidden,
        inexact,
    }
}

/// A styled block tag such as `[stderr] `.
fn tag(text: &'static str, style: Style) -> Span<'static> {
    Span::styled(text, style)
}

fn spaces(n: usize) -> Vec<Span<'static>> {
    if n == 0 {
        Vec::new()
    } else {
        vec![Span::raw(" ".repeat(n))]
    }
}

/// Wraps one source line: `spans` (a leading tag or marker span first, when there is one)
/// behind a non-copied `first_indent`, continuation rows hanging at `cont_indent`.
fn wrap_rows(
    spans: Vec<Span<'static>>,
    first_indent: usize,
    cont_indent: usize,
    width: usize,
) -> Vec<Row> {
    // A blank source line is an empty row: no padded gutter, nothing to copy but the break.
    if spans.iter().all(|s| s.content.is_empty()) {
        return vec![(Line::default(), RowMeta::hard(0))];
    }
    let wrapped = wrap_tagged_impl(
        spans
            .into_iter()
            .map(|span| TaggedSpan { span, link: None })
            .collect(),
        spaces(first_indent),
        spaces(cont_indent),
        width,
        true,
        first_indent,
    );
    wrapped.lines.into_iter().zip(wrapped.meta).collect()
}

/// A header: `tag` then `body` on one logical line, bounded to `max_rows` rows.
fn header(tag: Span<'static>, body: Vec<Span<'static>>, width: usize, max_rows: usize) -> Vec<Row> {
    let indent = tag.width();
    let mut spans = vec![tag];
    spans.extend(body);
    let mut rows = wrap_rows(spans, 0, indent, width);
    rows.truncate(max_rows.max(1));
    rows
}

/// A decor (never copied) truncation marker row: `tag` then `text`, or `text` behind `indent`.
fn marker_row(tag: Option<Span<'static>>, indent: usize, text: &str, width: usize) -> Row {
    let style = Style::default().fg(Color::DarkGray);
    let (spans, first, cont) = match tag {
        Some(tag) => {
            let w = tag.width();
            (vec![tag, Span::styled(text.to_string(), style)], 0, w)
        }
        None => (vec![Span::styled(text.to_string(), style)], indent, indent),
    };
    let (line, meta) = wrap_rows(spans, first, cont, width)
        .into_iter()
        .next()
        .unwrap_or_default();
    (
        line,
        RowMeta {
            decor: true,
            ..meta
        },
    )
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// What a cap hid, in the two exact units a truncation marker reports.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Hidden {
    /// Source lines with no row shown (including lines dropped before wrapping).
    lines: usize,
    /// Hidden wrapped rows of a source line the cap split (some of its rows are shown).
    rows: usize,
}

impl Hidden {
    /// Adds `n` whole source lines dropped before wrapping.
    fn plus_lines(self, n: usize) -> Self {
        Self {
            lines: self.lines + n,
            ..self
        }
    }

    /// Accounts for one source line's group of `len` rows of which `shown` are kept: a line
    /// with no row shown is a hidden line, a split line adds its cut-off rows, and a fully
    /// shown (or empty) group adds nothing.
    fn add_group(&mut self, len: usize, shown: usize) {
        if shown >= len {
            return;
        }
        if shown == 0 {
            self.lines += 1;
        } else {
            self.rows += len - shown;
        }
    }
}

/// The marker for `hidden` (or an unknown amount when `inexact`) cut at `cut`'s far end.
fn marker_text(hidden: Hidden, inexact: bool, cut: Cut) -> Option<String> {
    if inexact {
        return Some(
            match cut {
                Cut::Head => "… more output truncated",
                Cut::Tail => "… earlier output truncated",
            }
            .to_string(),
        );
    }
    let Hidden { lines, rows } = hidden;
    let (lines_word, rows_word) = match cut {
        Cut::Head => (("more line", "more lines"), ("more row", "more rows")),
        Cut::Tail => (
            ("earlier line", "earlier lines"),
            ("earlier row", "earlier rows"),
        ),
    };
    let count = match (lines, rows) {
        (0, 0) => return None,
        (0, rows) => plural(rows, rows_word.0, rows_word.1),
        (lines, 0) => plural(lines, lines_word.0, lines_word.1),
        (lines, rows) => format!(
            "{} (+{})",
            plural(lines, lines_word.0, lines_word.1),
            plural(rows, "row", "rows")
        ),
    };
    Some(match cut {
        Cut::Head => format!("… +{count}"),
        Cut::Tail => format!("… {count}"),
    })
}

/// Keep the first rows and count hidden source lines separately from split rows.
fn head_rows(groups: Vec<Vec<Row>>, cap: usize) -> (Vec<Row>, Hidden) {
    let mut rows = Vec::new();
    let mut hidden = Hidden::default();
    for group in groups {
        let room = cap.saturating_sub(rows.len());
        hidden.add_group(group.len(), room.min(group.len()));
        rows.extend(group.into_iter().take(room));
    }
    (rows, hidden)
}

/// Keeps the last `cap` rows of `groups` (one group per source line). Returns the rows and
/// what was hidden: groups with no row kept count as lines, and the dropped leading rows of the
/// one group the cap split count as rows. A continuation row left first becomes a `Hard` row
/// (keeping its gutter), since the row it continued is gone.
fn tail_rows(groups: Vec<Vec<Row>>, cap: usize) -> (Vec<Row>, Hidden) {
    let total: usize = groups.iter().map(Vec::len).sum();
    let mut skip = total.saturating_sub(cap);
    let mut hidden = Hidden::default();
    let mut rows = Vec::new();
    for group in groups {
        let drop = skip.min(group.len());
        skip -= drop;
        hidden.add_group(group.len(), group.len() - drop);
        rows.extend(group.into_iter().skip(drop));
    }
    if let Some((_, first)) = rows.first_mut()
        && first.join == RowJoin::Soft
    {
        first.join = RowJoin::Hard;
        first.sep = "".into();
        first.lead = "".into();
    }
    (rows, hidden)
}

/// A tagged block (`Thinking`, `Stderr`): the tag starts the first source line, later
/// lines hang at the tag's width, and only the newest `cap` rows are kept behind a tagged
/// decor marker, so the block stays identifiable when its first line is cut.
fn tagged_tail_block(
    tag: Span<'static>,
    text: &str,
    style: Style,
    cap: usize,
    width: usize,
) -> Vec<Row> {
    let indent = tag.width();
    let src = source_lines(text, cap, Cut::Tail);
    let starts_block = src.hidden == 0 && !src.inexact;
    let groups: Vec<Vec<Row>> = src
        .lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let content = Span::styled(l.clone(), style);
            if i == 0 && starts_block {
                wrap_rows(vec![tag.clone(), content], 0, indent, width)
            } else {
                wrap_rows(vec![content], indent, indent, width)
            }
        })
        .collect();
    if groups.is_empty() {
        return header(tag, Vec::new(), width, 1);
    }
    let (rows, hidden) = tail_rows(groups, cap);
    let mut out = Vec::with_capacity(rows.len() + 1);
    if let Some(m) = marker_text(hidden.plus_lines(src.hidden), src.inexact, Cut::Tail) {
        out.push(marker_row(Some(tag), indent, &m, width));
    }
    out.extend(rows);
    out
}

/// Error details under the turn result.
fn error_tail(text: &str, width: usize) -> Vec<Row> {
    let cap = RESULT_ERROR_TAIL_ROWS;
    let style = Style::default().fg(Color::Red);
    let src = source_lines(text, cap, Cut::Tail);
    let groups: Vec<Vec<Row>> = src
        .lines
        .iter()
        .map(|l| {
            wrap_rows(
                vec![Span::styled(l.clone(), style)],
                BODY_INDENT,
                BODY_INDENT,
                width,
            )
        })
        .collect();
    let (rows, hidden) = tail_rows(groups, cap);
    let marker = marker_text(hidden.plus_lines(src.hidden), src.inexact, Cut::Tail)
        .map(|m| marker_row(None, BODY_INDENT, &m, width));
    marker.into_iter().chain(rows).collect()
}

/// Bytes of header text (tool names, summaries, statuses) looked at per frame.
const HEADER_SLICE_BYTES: usize = 1024;

/// One-line cleaned header text (tabs expanded, ANSI and control characters removed),
/// bounded to [`HEADER_SLICE_BYTES`].
fn clean(s: &str) -> String {
    sanitize_log_line(str_head(s, HEADER_SLICE_BYTES).lines().next().unwrap_or(""))
        .trim()
        .to_string()
}

fn format_duration(ms: i64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

/// `in=… out=… total=…`, omitting absent parts; `total` falls back to `in + out`.
fn format_usage(usage: &TurnUsage) -> String {
    let total = usage
        .total_tokens
        .or(match (usage.input_tokens, usage.output_tokens) {
            (Some(i), Some(o)) => Some(i.saturating_add(o)),
            _ => None,
        });
    let parts: Vec<String> = [
        ("in", usage.input_tokens),
        ("out", usage.output_tokens),
        ("cached", usage.cached_tokens),
        ("total", total),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.map(|v| format!("{k}={v}")))
    .collect();
    if parts.is_empty() {
        "-".to_string()
    } else {
        parts.join(" ")
    }
}

#[cfg(test)]
#[path = "agent_stream_tests.rs"]
mod tests;
