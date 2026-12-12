//! Parsed `@agent` live stream rendering (interface.md §2 "Live `@agent` streams").
//!
//! [`render_agent_events`] turns the tailed transcript window into pre-wrapped rows with copy
//! metadata. Every row is built by [`wrap_tagged_impl`] with `preserve_leading_indent`, one
//! source line at a time, under three row shapes:
//!
//! - **Tagged first line** (`[text] `, `[tool] `, ...): the styled tag is the first *span*, so no
//!   leading whitespace can ever be recorded (and copied) in front of it.
//! - **Later line** of a block: a non-copied hanging indent of the block's width, then the
//!   line's own indentation (rendered up to the budget, the excess kept as `lead`).
//! - **Preview line** (`- ` / `+ ` / diff marker): a 4-cell gutter, then the marker span, then
//!   the source line with its indentation preserved; continuation rows hang at 6.
//!
//! Tags and markers are copied; hanging indents never are. Truncation markers are decor rows,
//! and count in two exact units: **lines** are source lines with no row shown, and **rows** are
//! the hidden wrapped rows of the one source line a cap split (`… +3 more lines (+2 rows)`,
//! `… 23 earlier rows`). Lines dropped before wrapping are never wrapped just to be counted.
//! Every returned row is at most `width` cells wide, and per-frame work is bounded by slicing
//! each source to [`SOURCE_SLICE_BYTES`] and a line count before wrapping.

use std::collections::HashMap;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use crate::board::TurnUsage;
use crate::stream::{TurnStreamEvent, derive_tool_summary, str_head, str_tail};

use super::data::sanitize_log_line;
use super::markdown::{LinkedLines, TaggedSpan, wrap_tagged_impl};
use super::selection::{BlockKey, RowJoin, RowMeta};

/// Rows of a `Thinking` block (its newest rows are kept).
const THINK_TAIL_ROWS: usize = 12;
/// Rows of a `Text` block (its newest rows are kept, so growing deltas stay visible).
const TEXT_TAIL_ROWS: usize = 30;
/// Rows of successful tool output (its first rows are kept).
const OK_OUTPUT_HEAD_ROWS: usize = 4;
/// Rows of failed tool output (its last rows are kept, where errors usually are).
const ERR_OUTPUT_TAIL_ROWS: usize = 10;
/// Rows of a failed `Result`'s error text.
const RESULT_ERROR_TAIL_ROWS: usize = 6;
/// Rows of a `Stderr` block.
const STDERR_TAIL_ROWS: usize = 8;
/// Rows of a `Raw` block.
const RAW_HEAD_ROWS: usize = 6;
/// Rows of a `[tool] Name: summary` header.
const TOOL_HEADER_MAX_ROWS: usize = 3;
/// `-` rows of one edit in a preview.
const PREVIEW_OLD_ROWS: usize = 4;
/// `+` rows of one edit in a preview.
const PREVIEW_NEW_ROWS: usize = 6;
/// `+` rows of a whole-file write in a preview.
const PREVIEW_WRITE_ROWS: usize = 8;
/// Edits of a multi-edit call rendered before `… +N more edits`.
const PREVIEW_MAX_CHUNKS: usize = 2;
/// Codex `file_change` entries listed before `… +N more`.
const PREVIEW_MAX_FILE_CHANGES: usize = 5;
/// Lines of one codex `file_change` diff.
const PREVIEW_DIFF_LINES: usize = 8;
/// Rows of a whole edit preview.
const PREVIEW_MAX_ROWS: usize = 16;
/// Bytes of any one source string looked at per frame.
const SOURCE_SLICE_BYTES: usize = 16 * 1024;
/// Hanging indent of bodies under a header (tool output, result errors).
const BODY_INDENT: usize = 4;
/// Gutter of edit-preview rows.
const PREVIEW_INDENT: usize = 4;
/// Hanging indent of edit-preview continuation rows.
const PREVIEW_CONT_INDENT: usize = 6;
/// Hanging indent of `Raw` continuation rows.
const RAW_CONT_INDENT: usize = 2;

/// Tools whose calls get an edit preview (matched case-insensitively).
const EDIT_TOOLS: &[&str] = &[
    "edit",
    "multiedit",
    "write",
    "edit_file",
    "write_file",
    "write_to_file",
    "create_file",
    "replace_file_content",
    "multi_replace_file_content",
    "file_change",
];
const OLD_KEYS: &[&str] = &[
    "old_string",
    "old_str",
    "old_text",
    "TargetContent",
    "Target",
];
const NEW_KEYS: &[&str] = &[
    "new_string",
    "new_str",
    "new_text",
    "ReplacementContent",
    "Replacement",
];
const CHUNK_KEYS: &[&str] = &["edits", "Edits", "ReplacementChunks", "chunks"];
const CONTENT_KEYS: &[&str] = &[
    "content",
    "Content",
    "CodeContent",
    "file_text",
    "contents",
    "code_edit",
];

type Row = (Line<'static>, RowMeta);

/// Renders the parsed live stream window: `events[i]` is event `base + i` of transcript epoch
/// `epoch`, and all of its rows share `BlockKey::Event(epoch, base + i)`.
pub(crate) fn render_agent_events(
    events: &[TurnStreamEvent],
    base: u64,
    epoch: u32,
    width: usize,
) -> LinkedLines {
    let width = width.max(1);
    let mut names: HashMap<&str, &str> = HashMap::new();
    for ev in events {
        if let TurnStreamEvent::ToolCall {
            name,
            call_id: Some(id),
            ..
        } = ev
            && !name.trim().is_empty()
        {
            names.insert(id.as_str(), name.as_str());
        }
    }

    let mut out = LinkedLines::default();
    for (i, ev) in events.iter().enumerate() {
        let block = BlockKey::Event(epoch, base + i as u64).id();
        for (line, mut meta) in render_event(ev, &names, width) {
            meta.block = block;
            out.push_line_meta(line, meta);
        }
    }
    out
}

fn render_event(ev: &TurnStreamEvent, names: &HashMap<&str, &str>, width: usize) -> Vec<Row> {
    let dim = Style::default().fg(Color::DarkGray);
    match ev {
        TurnStreamEvent::Init { runner, model, .. } => {
            // Codex's `thread.started` carries no model, so an unknown model is omitted.
            let mut detail = format!("runner={}", clean(runner));
            if let Some(model) = model.as_deref().map(clean).filter(|m| !m.is_empty()) {
                detail.push_str(&format!(" model={model}"));
            }
            header(
                tag("[init] ", dim),
                vec![Span::styled(detail, dim)],
                width,
                1,
            )
        }
        TurnStreamEvent::Thinking { text, .. } => tagged_tail_block(
            tag("[think] ", Style::default().fg(Color::Magenta)),
            text,
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            THINK_TAIL_ROWS,
            width,
        ),
        TurnStreamEvent::Text { text, .. } => tagged_tail_block(
            tag("[text] ", Style::default().fg(Color::Cyan)),
            text,
            Style::default().fg(Color::White),
            TEXT_TAIL_ROWS,
            width,
        ),
        TurnStreamEvent::ToolCall {
            name,
            input,
            summary,
            ..
        } => {
            let gray = Style::default().fg(Color::Gray);
            let name = clean(name);
            let summary = summary
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .or_else(|| derive_tool_summary(&name, input.as_ref()));
            let mut body = vec![Span::styled(
                name.clone(),
                gray.add_modifier(Modifier::BOLD),
            )];
            if let Some(summary) = summary {
                body.push(Span::styled(format!(": {}", clean(&summary)), gray));
            }
            let mut rows = header(
                tag("[tool] ", Style::default().fg(Color::Blue)),
                body,
                width,
                TOOL_HEADER_MAX_ROWS,
            );
            if is_edit_tool(&name)
                && let Some(input) = input
            {
                rows.extend(edit_preview(&name, input, width));
            }
            rows
        }
        TurnStreamEvent::ToolResult {
            name,
            call_id,
            output,
            exit_code,
            is_error,
            duration_ms,
        } => {
            let resolved = name
                .as_deref()
                .filter(|n| !n.trim().is_empty())
                .or_else(|| {
                    call_id
                        .as_deref()
                        .and_then(|id| names.get(id).copied())
                        .filter(|n| !n.trim().is_empty())
                })
                .unwrap_or("tool");
            let resolved = clean(resolved);
            let (tag_text, color) = if *is_error {
                ("[err] ", Color::Red)
            } else {
                ("[ok] ", Color::Green)
            };
            let mut detail = resolved.clone();
            if let Some(ms) = duration_ms {
                detail.push_str(&format!(" · {}", format_duration(*ms)));
            }
            if let Some(code) = exit_code.filter(|c| *c != 0) {
                detail.push_str(&format!(" · exit {code}"));
            }
            let mut rows = header(
                tag(tag_text, Style::default().fg(color)),
                vec![Span::styled(detail, Style::default().fg(Color::Gray))],
                width,
                1,
            );
            let output = output.as_deref().filter(|o| !o.trim().is_empty());
            if let Some(output) = output {
                if *is_error {
                    rows.extend(body_block(
                        output,
                        Style::default().fg(Color::Red),
                        ERR_OUTPUT_TAIL_ROWS,
                        Cut::Tail,
                        width,
                    ));
                } else if !is_edit_tool(&resolved) {
                    rows.extend(body_block(
                        output,
                        Style::default().fg(Color::Gray),
                        OK_OUTPUT_HEAD_ROWS,
                        Cut::Head,
                        width,
                    ));
                }
            }
            rows
        }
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
                rows.extend(body_block(
                    text,
                    Style::default().fg(Color::Red),
                    RESULT_ERROR_TAIL_ROWS,
                    Cut::Tail,
                    width,
                ));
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

/// A styled block tag such as `[text] `.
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

/// Keeps the first `cap` rows of `groups` (one group per source line), still grouped.
/// Returns the kept groups and what was hidden: groups with no row kept count as lines, and
/// the cut-off rows of the one group the cap split count as rows.
fn head_groups(groups: Vec<Vec<Row>>, cap: usize) -> (Vec<Vec<Row>>, Hidden) {
    let mut kept = Vec::new();
    let mut used = 0;
    let mut hidden = Hidden::default();
    for group in groups {
        let room = cap.saturating_sub(used);
        hidden.add_group(group.len(), room.min(group.len()));
        if room > 0 {
            let group: Vec<Row> = group.into_iter().take(room).collect();
            used += group.len();
            kept.push(group);
        }
    }
    (kept, hidden)
}

/// [`head_groups`], flattened to rows.
fn head_rows(groups: Vec<Vec<Row>>, cap: usize) -> (Vec<Row>, Hidden) {
    let (kept, hidden) = head_groups(groups, cap);
    (kept.into_iter().flatten().collect(), hidden)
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

/// A tagged block (`Text`, `Thinking`, `Stderr`): the tag starts the first source line, later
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

/// An untagged body under a header, hanging at [`BODY_INDENT`], capped to `cap` rows at `cut`.
fn body_block(text: &str, style: Style, cap: usize, cut: Cut, width: usize) -> Vec<Row> {
    let src = source_lines(text, cap, cut);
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
    let (rows, hidden) = match cut {
        Cut::Head => head_rows(groups, cap),
        Cut::Tail => tail_rows(groups, cap),
    };
    let marker = marker_text(hidden.plus_lines(src.hidden), src.inexact, cut)
        .map(|m| marker_row(None, BODY_INDENT, &m, width));
    match (cut, marker) {
        (Cut::Head, Some(m)) => rows.into_iter().chain(std::iter::once(m)).collect(),
        (Cut::Tail, Some(m)) => std::iter::once(m).chain(rows).collect(),
        (_, None) => rows,
    }
}

fn is_edit_tool(name: &str) -> bool {
    let lname = name.trim().to_ascii_lowercase();
    EDIT_TOOLS.contains(&lname.as_str())
}

/// One preview group: the rows of one source line (or one decor marker).
struct PreviewGroup {
    rows: Vec<Row>,
    decor: bool,
}

/// The rows of one preview line: `marker` (copied) then `text`, behind the preview gutter.
fn preview_line(marker: Span<'static>, text: Span<'static>, width: usize) -> Vec<Row> {
    wrap_rows(
        vec![marker, text],
        PREVIEW_INDENT,
        PREVIEW_CONT_INDENT,
        width,
    )
}

fn preview_marker(text: &str, width: usize) -> PreviewGroup {
    PreviewGroup {
        rows: vec![marker_row(None, PREVIEW_INDENT, text, width)],
        decor: true,
    }
}

/// One side of an edit (`-` old or `+` new), head-capped to `cap` rows with its own marker.
fn preview_side(text: &str, add: bool, cap: usize, width: usize, out: &mut Vec<PreviewGroup>) {
    let (marker, color) = if add {
        ("+ ", Color::Green)
    } else {
        ("- ", Color::Red)
    };
    let style = Style::default().fg(color);
    let src = source_lines(text, cap, Cut::Head);
    let groups: Vec<Vec<Row>> = src
        .lines
        .iter()
        .map(|l| {
            preview_line(
                Span::styled(marker, style),
                Span::styled(l.clone(), style),
                width,
            )
        })
        .collect();
    let (kept, hidden) = head_groups(groups, cap);
    out.extend(
        kept.into_iter()
            .map(|rows| PreviewGroup { rows, decor: false }),
    );
    if let Some(m) = marker_text(hidden.plus_lines(src.hidden), src.inexact, Cut::Head) {
        out.push(preview_marker(&m, width));
    }
}

fn first_str<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str))
}

/// Renders a single edit (`old` / `new` strings) of `obj`, or returns false when it has none.
fn preview_edit(
    obj: &serde_json::Map<String, Value>,
    width: usize,
    out: &mut Vec<PreviewGroup>,
) -> bool {
    let old = first_str(obj, OLD_KEYS);
    let new = first_str(obj, NEW_KEYS);
    if old.is_none() && new.is_none() {
        return false;
    }
    if let Some(old) = old {
        preview_side(old, false, PREVIEW_OLD_ROWS, width, out);
    }
    if let Some(new) = new {
        preview_side(new, true, PREVIEW_NEW_ROWS, width, out);
    }
    true
}

/// Codex `file_change`: one `kind path` row per change (plus its diff, if any).
fn preview_file_changes(input: &Value, width: usize, out: &mut Vec<PreviewGroup>) {
    let changes = match input {
        Value::Array(arr) => arr,
        Value::Object(obj) => match obj.get("changes").and_then(Value::as_array) {
            Some(arr) => arr,
            None => return,
        },
        _ => return,
    };
    let valid: Vec<(&str, Option<&str>, Option<&str>)> = changes
        .iter()
        .filter_map(|change| {
            let path = change
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|p| !p.is_empty())?;
            let kind = change
                .get("kind")
                .and_then(|k| k.as_str().or_else(|| k.get("type").and_then(Value::as_str)))
                .map(str::trim)
                .filter(|k| !k.is_empty());
            let diff = change
                .get("diff")
                .or_else(|| change.get("unified_diff"))
                .and_then(Value::as_str);
            Some((path, kind, diff))
        })
        .collect();
    let gray = Style::default().fg(Color::Gray);
    for (path, kind, diff) in valid.iter().take(PREVIEW_MAX_FILE_CHANGES) {
        let rows = match kind {
            Some(kind) => preview_line(
                Span::styled(
                    format!("{} ", clean(kind)),
                    Style::default().fg(Color::Yellow),
                ),
                Span::styled(clean(path), gray),
                width,
            ),
            None => wrap_rows(
                vec![Span::styled(clean(path), gray)],
                PREVIEW_INDENT,
                PREVIEW_CONT_INDENT,
                width,
            ),
        };
        out.push(PreviewGroup { rows, decor: false });
        if let Some(diff) = diff {
            preview_diff(diff, width, out);
        }
    }
    if valid.len() > PREVIEW_MAX_FILE_CHANGES {
        out.push(preview_marker(
            &format!("… +{} more", valid.len() - PREVIEW_MAX_FILE_CHANGES),
            width,
        ));
    }
}

/// The first [`PREVIEW_DIFF_LINES`] lines of a unified diff, each line's first character
/// as its (colored) marker span.
fn preview_diff(diff: &str, width: usize, out: &mut Vec<PreviewGroup>) {
    let src = source_lines(diff, PREVIEW_DIFF_LINES, Cut::Head);
    for line in &src.lines {
        let mut chars = line.chars();
        let first = chars.next().map(String::from).unwrap_or_default();
        let rest: String = chars.collect();
        let style = match first.as_str() {
            "+" => Style::default().fg(Color::Green),
            "-" => Style::default().fg(Color::Red),
            "@" => Style::default().fg(Color::Cyan),
            _ => Style::default().fg(Color::Gray),
        };
        out.push(PreviewGroup {
            rows: preview_line(Span::styled(first, style), Span::styled(rest, style), width),
            decor: false,
        });
    }
    let hidden = Hidden {
        lines: src.hidden,
        rows: 0,
    };
    if let Some(m) = marker_text(hidden, src.inexact, Cut::Head) {
        out.push(preview_marker(&m, width));
    }
}

/// A single edit, else the first [`PREVIEW_MAX_CHUNKS`] chunks (separated by a decor `@@`
/// row, as unified-diff hunks are), else a whole-file write.
fn preview_edit_input(
    obj: &serde_json::Map<String, Value>,
    width: usize,
    out: &mut Vec<PreviewGroup>,
) {
    if preview_edit(obj, width, out) {
        return;
    }
    let chunks = CHUNK_KEYS
        .iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_array))
        .filter(|c| !c.is_empty());
    if let Some(chunks) = chunks {
        let mut rendered_any = false;
        for chunk in chunks.iter().take(PREVIEW_MAX_CHUNKS) {
            let Some(c) = chunk.as_object() else {
                continue;
            };
            let mut groups = Vec::new();
            preview_edit(c, width, &mut groups);
            if groups.is_empty() {
                continue;
            }
            if rendered_any {
                out.push(preview_marker("@@", width));
            }
            rendered_any = true;
            out.extend(groups);
        }
        if chunks.len() > PREVIEW_MAX_CHUNKS {
            let more = chunks.len() - PREVIEW_MAX_CHUNKS;
            out.push(preview_marker(
                &format!("… +{}", plural(more, "more edit", "more edits")),
                width,
            ));
        }
    } else if let Some(content) = first_str(obj, CONTENT_KEYS) {
        preview_side(content, true, PREVIEW_WRITE_ROWS, width, out);
    }
}

/// A compact, bounded preview of a file-editing tool call (the path is in the header).
fn edit_preview(name: &str, input: &Value, width: usize) -> Vec<Row> {
    let mut groups: Vec<PreviewGroup> = Vec::new();
    if name.trim().eq_ignore_ascii_case("file_change") {
        preview_file_changes(input, width, &mut groups);
    } else if let Some(obj) = input.as_object() {
        preview_edit_input(obj, width, &mut groups);
    }

    // Overall cap, counted in rows; the marker counts hidden source lines and split rows
    // (decor rows cut by it are not counted).
    let total: usize = groups.iter().map(|g| g.rows.len()).sum();
    if total <= PREVIEW_MAX_ROWS {
        return groups.into_iter().flat_map(|g| g.rows).collect();
    }
    let mut rows = Vec::new();
    let mut hidden = Hidden::default();
    for g in groups {
        let room = PREVIEW_MAX_ROWS.saturating_sub(rows.len());
        if !g.decor {
            hidden.add_group(g.rows.len(), room.min(g.rows.len()));
        }
        rows.extend(g.rows.into_iter().take(room));
    }
    let text = marker_text(hidden, false, Cut::Head).unwrap_or_else(|| "… more".to_string());
    rows.push(marker_row(None, PREVIEW_INDENT, &text, width));
    rows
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
