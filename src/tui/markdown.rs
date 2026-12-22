//! CommonMark + GFM Markdown renderer for the native Mission Control TUI.
//!
//! Converts Markdown message bodies, pinned summaries, and inline Briefing text
//! into width-bounded, Mission-Control-styled [`ratatui::text::Line`]s and
//! [`ratatui::text::Span`]s using `pulldown-cmark` (`default-features = false`).

use std::ops::Range;

use chrono::{DateTime, NaiveDateTime, Utc};
use chrono_tz::Tz;
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::board::queries::extract_mention_token;

use super::data::sanitize_log_line;
use super::selection::{BlockId, RowJoin, RowMeta, set_block};

/// Options controlling Markdown rendering style and mention highlighting.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MarkdownOptions<'a> {
    pub base_style: Style,
    /// When `Some`, only `@handle` tokens whose handle appears in this slice are
    /// highlighted (matching Board `Message.mentions` routing). When `None`, any
    /// syntactically routable `@handle` is highlighted.
    pub allowed_mentions: Option<&'a [String]>,
    /// Zone `[label](time:<instant>)` links render in (the Board's stored display zone).
    /// Defaults to UTC.
    pub display_tz: Tz,
}

fn parser_options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS
}

/// Style patched over every rendered cell of the hovered internal ticket link. It only sets
/// colors, so the cells keep their `BOLD`/`ITALIC`/`CROSSED_OUT`/`UNDERLINED` modifiers.
pub(crate) const TICKET_LINK_HOVER_STYLE: Style = Style::new().fg(Color::Black).bg(Color::Cyan);

const TICKET_SCHEME: &str = "ticket:";

const TIME_SCHEME: &str = "time:";

/// A rendered span plus the internal ticket link it belongs to (an index into the
/// accompanying `targets` list), if any.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TaggedSpan {
    pub span: Span<'static>,
    pub link: Option<usize>,
}

impl TaggedSpan {
    fn plain(span: Span<'static>) -> Self {
        Self { span, link: None }
    }
}

/// One visual run of a ticket link on a rendered line: `width` cells starting at display
/// column `col` of `line`, belonging to `targets[link]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LinkSeg {
    pub line: usize,
    pub col: usize,
    pub width: usize,
    pub link: usize,
}

/// Rendered lines plus the exact cell geometry of every internal ticket link in them, and
/// one [`RowMeta`] per line describing how the line copies back to source text.
#[derive(Debug, Clone, Default)]
pub(crate) struct LinkedLines {
    pub lines: Vec<Line<'static>>,
    pub links: Vec<LinkSeg>,
    /// Ticket ids, indexed by [`LinkSeg::link`]. One entry per rendered link, so two links to
    /// the same ticket stay distinct (hover highlights only the hovered one).
    pub targets: Vec<String>,
    /// Copy metadata, parallel to `lines`.
    pub meta: Vec<RowMeta>,
}

impl LinkedLines {
    /// Lines that each start a logical line with no gutter.
    pub(crate) fn from_lines(lines: Vec<Line<'static>>) -> Self {
        let meta = vec![RowMeta::default(); lines.len()];
        Self {
            lines,
            meta,
            ..Self::default()
        }
    }

    pub(crate) fn push_line(&mut self, line: Line<'static>) {
        self.push_line_meta(line, RowMeta::default());
    }

    pub(crate) fn push_line_meta(&mut self, line: Line<'static>, meta: RowMeta) {
        self.lines.push(line);
        self.meta.push(meta);
    }

    /// Appends `other` below these lines, offsetting its line and link indices.
    pub(crate) fn append(&mut self, other: LinkedLines) {
        debug_assert_eq!(other.lines.len(), other.meta.len());
        let line_off = self.lines.len();
        let link_off = self.targets.len();
        self.links
            .extend(other.links.into_iter().map(|seg| LinkSeg {
                line: seg.line + line_off,
                link: seg.link + link_off,
                ..seg
            }));
        self.lines.extend(other.lines);
        self.meta.extend(other.meta);
        self.targets.extend(other.targets);
        debug_assert_eq!(self.lines.len(), self.meta.len());
    }

    /// Tags every row with `block` (row numbers are assigned when the pane is rendered).
    pub(crate) fn set_block(&mut self, block: BlockId) {
        set_block(&mut self.meta, block);
    }

    /// [`Self::append`] with every appended row tagged `block`.
    pub(crate) fn append_block(&mut self, mut other: LinkedLines, block: BlockId) {
        other.set_block(block);
        self.append(other);
    }
}

/// Wrapped rows from [`wrap_tagged_impl`]: lines, copy metadata and link segments (relative
/// to the returned lines).
#[derive(Debug, Clone, Default)]
pub(crate) struct WrappedRows {
    pub lines: Vec<Line<'static>>,
    pub meta: Vec<RowMeta>,
    pub segs: Vec<LinkSeg>,
}

/// Rows plus their metadata and link segments; the only way [`BlockRenderer`] adds rows, so
/// the three can never drift apart.
#[derive(Debug, Clone, Default)]
struct RowBuf {
    lines: Vec<Line<'static>>,
    meta: Vec<RowMeta>,
    links: Vec<LinkSeg>,
}

impl RowBuf {
    fn len(&self) -> usize {
        self.lines.len()
    }

    fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    fn push(&mut self, line: Line<'static>, meta: RowMeta) {
        self.lines.push(line);
        self.meta.push(meta);
    }

    /// Pushes a row that starts a logical line, never copying its first `gutter` cells.
    fn push_hard(&mut self, line: Line<'static>, gutter: usize) {
        let gutter = gutter.min(line.width()).min(u16::MAX as usize) as u16;
        self.push(line, RowMeta::hard(gutter));
    }

    /// Appends wrapped rows, shifting their link segments to absolute line indices.
    fn extend_wrapped(&mut self, wrapped: WrappedRows) {
        let offset = self.lines.len();
        self.links
            .extend(wrapped.segs.into_iter().map(|seg| LinkSeg {
                line: seg.line + offset,
                ..seg
            }));
        self.lines.extend(wrapped.lines);
        self.meta.extend(wrapped.meta);
    }

    /// Drops the first `n` rows (and their link segments), shifting the rest up.
    fn drain_front(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        self.lines.drain(..n);
        self.meta.drain(..n);
        self.links.retain(|seg| seg.line >= n);
        for seg in &mut self.links {
            seg.line -= n;
        }
    }

    fn pop_back(&mut self) {
        self.lines.pop();
        self.meta.pop();
        let len = self.lines.len();
        self.links.retain(|seg| seg.line < len);
    }

    fn last(&self) -> Option<&Line<'static>> {
        self.lines.last()
    }
}

/// Block-level marker styles that differ between rendering surfaces.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlockStyle {
    pub ordered_marker: Style,
    pub bullet_marker: Style,
}

impl Default for BlockStyle {
    fn default() -> Self {
        Self {
            ordered_marker: Style::default().fg(Color::DarkGray),
            bullet_marker: Style::default().fg(Color::DarkGray),
        }
    }
}

/// True when a link destination uses the internal `ticket:` scheme (ASCII case-insensitive).
fn has_ticket_scheme(dest: &str) -> bool {
    dest.get(..TICKET_SCHEME.len())
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(TICKET_SCHEME))
}

/// The ticket id of a `ticket:<id>` link destination, sanitized like any other URL
/// (`sanitize_log_line` + trim). `None` for other schemes and for an empty id. The id is
/// taken literally (no percent-decoding).
pub(crate) fn ticket_link_target(dest: &str) -> Option<String> {
    if !has_ticket_scheme(dest) {
        return None;
    }
    let clean = sanitize_log_line(&dest[TICKET_SCHEME.len()..]);
    let id = clean.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// True when a link destination uses the internal `time:` scheme (ASCII case-insensitive).
fn has_time_scheme(dest: &str) -> bool {
    dest.get(..TIME_SCHEME.len())
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(TIME_SCHEME))
}

/// The instant of a `time:<instant>` link destination, sanitized like any other URL
/// (`sanitize_log_line` + trim). Accepts RFC 3339 with any offset (converted to UTC) or the
/// minute-precision UTC form `YYYY-MM-DDTHH:MMZ`. `None` for other schemes and for anything
/// that does not name an unambiguous instant (e.g. a zone-less `2026-12-09T16:01`).
pub(crate) fn time_link_instant(dest: &str) -> Option<DateTime<Utc>> {
    if !has_time_scheme(dest) {
        return None;
    }
    let clean = sanitize_log_line(&dest[TIME_SCHEME.len()..]);
    let rest = clean.trim();
    if let Ok(instant) = DateTime::parse_from_rfc3339(rest) {
        return Some(instant.with_timezone(&Utc));
    }
    let naive = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z'))?;
    NaiveDateTime::parse_from_str(naive, "%Y-%m-%dT%H:%M")
        .ok()
        .map(|n| n.and_utc())
}

/// The rendered form of a `time:` link: `MM-DD HH:MM` in `tz`.
pub(crate) fn format_time_link(instant: DateTime<Utc>, tz: Tz) -> String {
    instant.with_timezone(&tz).format("%m-%d %H:%M").to_string()
}

/// Renders CommonMark + GFM Markdown into width-bounded, Mission-Control-styled
/// ratatui lines.
///
/// Every emitted line is pre-wrapped on grapheme boundaries with wrap-point
/// whitespace dropped so `line.width() <= available_width` (for any viewport
/// wide enough to hold a single grapheme) and container prefixes (reply indent,
/// blockquote bars, list hanging indents, code block bars) stay aligned.
#[cfg(test)]
pub(crate) fn render_markdown_lines(
    input: &str,
    base_indent: &str,
    available_width: usize,
    opts: MarkdownOptions<'_>,
) -> Vec<Line<'static>> {
    render_markdown_linked(input, base_indent, available_width, opts).lines
}

/// [`render_markdown_lines`] plus the cell geometry of every internal ticket link
/// (`[label](ticket:<id>)`).
pub(crate) fn render_markdown_linked(
    input: &str,
    base_indent: &str,
    available_width: usize,
    opts: MarkdownOptions<'_>,
) -> LinkedLines {
    render_markdown_linked_styled(
        input,
        base_indent,
        available_width,
        opts,
        BlockStyle::default(),
    )
}

/// [`render_markdown_linked`] with surface-specific list marker styles.
pub(crate) fn render_markdown_linked_styled(
    input: &str,
    base_indent: &str,
    available_width: usize,
    opts: MarkdownOptions<'_>,
    block_style: BlockStyle,
) -> LinkedLines {
    if input.trim().is_empty() {
        return LinkedLines::default();
    }

    let width = available_width.max(1);
    let mut renderer = BlockRenderer::new(input, base_indent, width, opts, block_style);
    let parser = Parser::new_ext(input, parser_options()).into_offset_iter();
    for (event, range) in parser {
        renderer.handle_event(event, range);
    }
    renderer.finish()
}

/// Renders single-line inline CommonMark + GFM (`**bold**`, `*italic*`,
/// `~~strike~~`, `` `code` ``, `[label](url)`, nested combinations, and
/// `@mentions`) into styled spans without triggering block-level constructs
/// (`#`, `-`, `1.`, `>`, `---`, 4-space indent).
#[cfg(test)]
pub(crate) fn render_inline_markdown(input: &str, opts: MarkdownOptions<'_>) -> Vec<Span<'static>> {
    let (tagged, _) = render_inline_markdown_linked(input, opts);
    let mut out = Vec::with_capacity(tagged.len());
    for t in tagged {
        push_merged_span(&mut out, t.span.content.as_ref(), t.span.style);
    }
    out
}

/// [`render_inline_markdown`] keeping internal ticket link tags: spans of a
/// `[label](ticket:<id>)` link carry an index into the returned targets.
pub(crate) fn render_inline_markdown_linked(
    input: &str,
    opts: MarkdownOptions<'_>,
) -> (Vec<TaggedSpan>, Vec<String>) {
    if input.is_empty() {
        return (Vec::new(), Vec::new());
    }
    if input.trim().is_empty() {
        let clean = sanitize_log_line(input);
        let spans = if clean.is_empty() {
            Vec::new()
        } else {
            vec![TaggedSpan::plain(Span::styled(clean, opts.base_style))]
        };
        return (spans, Vec::new());
    }

    let collapsed = collapse_newlines_to_spaces(input);
    let prefixed = format!("x {collapsed}");

    let mut state = InlineState::new(&prefixed, opts);
    let parser = Parser::new_ext(&prefixed, parser_options()).into_offset_iter();
    for (event, range) in parser {
        match event {
            Event::Start(tag) => state.start_inline_tag(tag),
            Event::End(tag_end) => state.end_inline_tag(tag_end),
            Event::Text(text) => state.push_text(text.as_ref(), range),
            Event::Code(code) => state.push_code(code.as_ref()),
            Event::InlineHtml(html) | Event::Html(html) => state.push_text(html.as_ref(), range),
            Event::SoftBreak | Event::HardBreak => state.push_literal(" ", state.current_style()),
            _ => {}
        }
    }

    let targets = std::mem::take(&mut state.targets);
    let mut spans = state.finish();
    strip_inline_sentinel(&mut spans);
    (spans, targets)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BriefingSection {
    Preamble,
    Needs,
    Fyi,
    Shipped,
}

/// The section a briefing line starts when it is a marker line (see
/// [`crate::board::briefing::briefing_marker`]).
fn briefing_marker(line: &str) -> Option<BriefingSection> {
    use crate::board::briefing::{BriefingMarker, briefing_marker as marker};
    match marker(line)? {
        BriefingMarker::NeedsInput => Some(BriefingSection::Needs),
        BriefingMarker::Fyi => Some(BriefingSection::Fyi),
        BriefingMarker::Shipped => Some(BriefingSection::Shipped),
    }
}

/// Byte range of every source line, including its line ending.
fn source_line_ranges(text: &str) -> Vec<Range<usize>> {
    let mut start = 0usize;
    text.split_inclusive('\n')
        .map(|line| {
            let range = start..start + line.len();
            start = range.end;
            range
        })
        .collect()
}

/// One entry per source line: `true` when the line may never start a briefing section even
/// if it looks like a marker, because splitting the briefing there would cut a construct
/// that the full CommonMark parse keeps whole.
///
/// - A line touched by a code block (fenced or indented, even a single indented line) or an
///   HTML block is always ineligible: these blocks show their lines literally.
/// - Every line touched by a code span, inline HTML, link, image, emphasis, strong,
///   strikethrough, table, (setext) heading or metadata block that spans more than one line
///   is ineligible, including its opening and closing lines.
///
/// So a marker line only ever holds single-line inline constructs, and parsing it alone
/// yields the same links as the full parse.
fn briefing_marker_ineligible_lines(text: &str) -> Vec<bool> {
    let lines = source_line_ranges(text);
    let mut mask = vec![false; lines.len()];
    if lines.is_empty() {
        return mask;
    }
    let line_of = |byte: usize| lines.partition_point(|r| r.start <= byte).saturating_sub(1);
    let bytes = text.as_bytes();
    for (event, range) in Parser::new_ext(text, parser_options()).into_offset_iter() {
        // Block literals: masked even when they cover a single line.
        let always = matches!(event, Event::Start(Tag::CodeBlock(_) | Tag::HtmlBlock));
        // Other boundary-unsafe constructs: masked only when they span several lines.
        let spanning = matches!(
            event,
            Event::Code(_)
                | Event::InlineHtml(_)
                | Event::InlineMath(_)
                | Event::DisplayMath(_)
                | Event::Start(
                    Tag::Link { .. }
                        | Tag::Image { .. }
                        | Tag::Emphasis
                        | Tag::Strong
                        | Tag::Strikethrough
                        | Tag::Table(_)
                        | Tag::Heading { .. }
                        | Tag::MetadataBlock(_)
                )
        );
        if !always && !spanning {
            continue;
        }
        let mut end = range.end.min(bytes.len());
        while end > range.start && matches!(bytes[end - 1], b'\n' | b'\r') {
            end -= 1;
        }
        let first = line_of(range.start);
        let last = line_of(end.saturating_sub(1).max(range.start));
        if always || last > first {
            for ineligible in &mut mask[first..=last] {
                *ineligible = true;
            }
        }
    }
    mask
}

/// Events whose presence may legitimately differ between the full parse and a section's
/// own parse: containers opened before a cut (or reopened after it) and line breaks.
fn is_section_context_event(event: &Event<'_>) -> bool {
    matches!(
        event,
        Event::SoftBreak
            | Event::HardBreak
            | Event::Start(Tag::Paragraph | Tag::List(_) | Tag::Item | Tag::BlockQuote(_))
            | Event::End(
                TagEnd::Paragraph | TagEnd::List(_) | TagEnd::Item | TagEnd::BlockQuote(_)
            )
    )
}

/// True when parsing `text[region]` on its own yields the same leaf events (text, code,
/// links, code/HTML blocks, headings, tables, …) at the same source offsets as the full parse
/// `full` does for that region, i.e. cutting the briefing at the region's edges does not
/// change how its lines are interpreted.
fn region_parses_like_full<'a>(
    text: &'a str,
    full: &[(Event<'a>, Range<usize>)],
    region: Range<usize>,
) -> bool {
    let mut expected = full.iter().filter(|(_, r)| region.contains(&r.start));
    let mut actual = Parser::new_ext(&text[region.clone()], parser_options())
        .into_offset_iter()
        .filter(|(event, _)| !is_section_context_event(event));
    loop {
        match (expected.next(), actual.next()) {
            (None, None) => return true,
            (Some((want, want_range)), Some((got, got_range)))
                if *want == got
                    && want_range.start == got_range.start + region.start
                    && want_range.end == got_range.end + region.start => {}
            _ => return false,
        }
    }
}

/// Line indices of the marker lines the briefing is split at. A marker line is a cut only
/// when it is eligible (see [`briefing_marker_ineligible_lines`]) and every resulting section
/// body parses on its own exactly as it does inside the full document: e.g. in
/// `FYI\n    [T-42](ticket:T-42)` the indented line continues the `FYI` paragraph, but on
/// its own it would be an indented code block, so `FYI` stays body text. A section that
/// diverges drops the cut that starts it (the preamble drops the first cut) and the check
/// repeats until every section agrees.
fn briefing_cuts(text: &str, lines: &[Range<usize>]) -> Vec<usize> {
    let ineligible = briefing_marker_ineligible_lines(text);
    let mut cuts: Vec<usize> = (0..lines.len())
        .filter(|&i| !ineligible[i] && briefing_marker(&text[lines[i].clone()]).is_some())
        .collect();
    if cuts.is_empty() {
        return cuts;
    }
    let full: Vec<(Event<'_>, Range<usize>)> = Parser::new_ext(text, parser_options())
        .into_offset_iter()
        .filter(|(event, _)| !is_section_context_event(event))
        .collect();
    'check: while !cuts.is_empty() {
        let mut start = 0usize;
        for k in 0..cuts.len() {
            if !region_parses_like_full(text, &full, start..lines[cuts[k]].start) {
                cuts.remove(k.saturating_sub(1));
                continue 'check;
            }
            start = lines[cuts[k]].end;
        }
        if !region_parses_like_full(text, &full, start..text.len()) {
            cuts.pop();
            continue 'check;
        }
        break;
    }
    cuts
}

/// Renders the Director's `#general` briefing: CommonMark block context is kept across the
/// whole text, which is split into sections at marker lines whose cut keeps every section
/// parsing as in the full document (see [`briefing_cuts`]). Marker lines render as Red (`NEEDS…`),
/// Cyan (`FYI…`), or Green (`RECENTLY SHIPPED…`) bold headings, and each section body as indented Markdown (White with Yellow
/// ordered-list markers under `NEEDS`, Gray elsewhere), pre-wrapped to `width`.
pub(crate) fn render_briefing_linked(text: &str, width: usize, tz: Tz) -> LinkedLines {
    if text.trim().is_empty() {
        return LinkedLines::from_lines(vec![
            Line::from(Span::styled(
                "Nothing needs your input.",
                Style::default().fg(Color::Green),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "The Director maintains this briefing with open questions, FYIs, and recently shipped changes.",
                Style::default().fg(Color::DarkGray),
            )),
        ]);
    }

    let lines = source_line_ranges(text);
    let mut out = LinkedLines::default();
    let mut section = BriefingSection::Preamble;
    let mut heading: Option<usize> = None;
    let mut body_start = 0usize;
    for idx in briefing_cuts(text, &lines) {
        let range = &lines[idx];
        let Some(next) = briefing_marker(&text[range.clone()]) else {
            continue;
        };
        render_briefing_section(
            &mut out,
            text,
            &lines,
            section,
            heading,
            body_start..range.start,
            width,
            tz,
        );
        section = next;
        heading = Some(idx);
        body_start = range.end;
    }
    render_briefing_section(
        &mut out,
        text,
        &lines,
        section,
        heading,
        body_start..text.len(),
        width,
        tz,
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn render_briefing_section(
    out: &mut LinkedLines,
    text: &str,
    lines: &[Range<usize>],
    section: BriefingSection,
    heading: Option<usize>,
    body: Range<usize>,
    width: usize,
    tz: Tz,
) {
    if let Some(h) = heading {
        let blank_before = h > 0 && text[lines[h - 1].clone()].trim().is_empty();
        if blank_before && !out.lines.is_empty() {
            out.push_line(Line::from(""));
        }
        let color = match section {
            BriefingSection::Needs => Color::Red,
            BriefingSection::Shipped => Color::Green,
            BriefingSection::Preamble | BriefingSection::Fyi => Color::Cyan,
        };
        let (spans, targets) = render_inline_markdown_linked(
            text[lines[h].clone()].trim(),
            MarkdownOptions {
                base_style: Style::default().fg(color).add_modifier(Modifier::BOLD),
                allowed_mentions: None,
                display_tz: tz,
            },
        );
        let wrapped = wrap_tagged_spans(spans, Vec::new(), Vec::new(), width, 0);
        out.append(LinkedLines {
            lines: wrapped.lines,
            links: wrapped.segs,
            targets,
            meta: wrapped.meta,
        });
    }

    let (base, block_style) = if section == BriefingSection::Needs {
        (
            Color::White,
            BlockStyle {
                ordered_marker: Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
                bullet_marker: Style::default().fg(Color::DarkGray),
            },
        )
    } else {
        (Color::Gray, BlockStyle::default())
    };
    out.append(render_markdown_linked_styled(
        &text[body],
        "  ",
        width,
        MarkdownOptions {
            base_style: Style::default().fg(base),
            allowed_mentions: None,
            display_tz: tz,
        },
        block_style,
    ));
}

fn collapse_newlines_to_spaces(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push(' ');
        } else if ch == '\n' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn strip_inline_sentinel(spans: &mut Vec<TaggedSpan>) {
    let Some(first) = spans.first_mut().map(|t| &mut t.span) else {
        return;
    };
    let stripped = first
        .content
        .strip_prefix("x ")
        .or_else(|| first.content.strip_prefix('x'));
    if let Some(rest) = stripped {
        if rest.is_empty() {
            spans.remove(0);
        } else {
            first.content = rest.to_string().into();
        }
    }
}

fn is_mention_trim_punct(c: char) -> bool {
    matches!(
        c,
        '(' | ')' | '[' | ']' | ',' | '.' | ':' | ';' | '!' | '?' | '"' | '\''
    )
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

fn tagged_width(spans: &[TaggedSpan]) -> usize {
    spans.iter().map(|t| t.span.width()).sum()
}

pub(crate) fn push_merged_span(out: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
        return;
    }
    out.push(Span::styled(text.to_string(), style));
}

pub(crate) fn push_merged_tagged(
    out: &mut Vec<TaggedSpan>,
    text: &str,
    style: Style,
    link: Option<usize>,
) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.span.style == style
        && last.link == link
    {
        last.span.content.to_mut().push_str(text);
        return;
    }
    out.push(TaggedSpan {
        span: Span::styled(text.to_string(), style),
        link,
    });
}

/// Appends one [`LinkSeg`] per maximal run of same-link cells in `row`, whose first span
/// starts at display column `start_col` of rendered line `line`.
fn push_row_link_segs(row: &[TaggedSpan], start_col: usize, line: usize, out: &mut Vec<LinkSeg>) {
    let row_start = out.len();
    let mut col = start_col;
    for t in row {
        let w = t.span.width();
        if let Some(link) = t.link
            && w > 0
        {
            let extends_last = out.len() > row_start
                && out
                    .last()
                    .is_some_and(|last| last.link == link && last.col + last.width == col);
            if extends_last {
                if let Some(last) = out.last_mut() {
                    last.width += w;
                }
            } else {
                out.push(LinkSeg {
                    line,
                    col,
                    width: w,
                    link,
                });
            }
        }
        col += w;
    }
}

/// Sanitizes a slice of `(char, Option<source_byte_offset>)` pairs with the exact
/// same ANSI/control-character rules as [`sanitize_log_line`], preserving each
/// surviving character's optional byte offset in the original Markdown source.
fn sanitize_chars_with_offsets(raw: &[(char, Option<usize>)]) -> (String, Vec<Option<usize>>) {
    let mut out = String::with_capacity(raw.len());
    let mut offsets = Vec::with_capacity(raw.len());
    let mut i = 0usize;

    while i < raw.len() {
        let (ch, off) = raw[i];
        i += 1;
        if ch == '\x1b' {
            match raw.get(i).map(|&(c, _)| c) {
                // CSI: ESC [ <params>* <intermediates>* <final 0x40..=0x7E>
                Some('[') => {
                    i += 1;
                    while i < raw.len() {
                        let c = raw[i].0;
                        i += 1;
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... (BEL | ST)
                Some(']') => {
                    i += 1;
                    while i < raw.len() {
                        let c = raw[i].0;
                        i += 1;
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && raw.get(i).map(|&(next, _)| next) == Some('\\') {
                            i += 1;
                            break;
                        }
                    }
                }
                // DCS / SOS / PM / APC: ESC (P|X|^|_) ... ST
                Some('P' | 'X' | '^' | '_') => {
                    i += 1;
                    while i < raw.len() {
                        let c = raw[i].0;
                        i += 1;
                        if c == '\x1b' && raw.get(i).map(|&(next, _)| next) == Some('\\') {
                            i += 1;
                            break;
                        }
                    }
                }
                // nF sequence: ESC <intermediates 0x20..=0x2F>+ <final 0x30..=0x7E>
                Some(c) if (' '..='/').contains(&c) => {
                    i += 1;
                    while i < raw.len() {
                        let c2 = raw[i].0;
                        i += 1;
                        if ('0'..='~').contains(&c2) {
                            break;
                        }
                    }
                }
                // 2-byte Fe/Fp/Fs sequence: ESC <0x30..=0x7E>
                Some(c) if ('0'..='~').contains(&c) => {
                    i += 1;
                }
                _ => {}
            }
            continue;
        }

        if ch == '\t' {
            for _ in 0..4 {
                out.push(' ');
                offsets.push(None);
            }
        } else if !ch.is_control() {
            out.push(ch);
            offsets.push(off);
        }
    }

    (out, offsets)
}

#[derive(Debug, Clone)]
enum InlinePiece {
    Text {
        text: String,
        style: Style,
        /// Present when `&source[range] == text`, giving exact source byte offsets.
        exact_source_range: Option<Range<usize>>,
        scan_mentions: bool,
        link: Option<usize>,
    },
    Literal {
        text: String,
        style: Style,
        link: Option<usize>,
    },
}

struct SanitizedSegment {
    text: String,
    style: Style,
    char_src_offsets: Vec<Option<usize>>,
    scan_mentions: bool,
    link: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkKind {
    /// Any non-`ticket:` link: styled, with a ` (url)` suffix.
    External,
    /// A `ticket:` link: the index into `targets`, or `None` when the id is empty (the
    /// label then renders as plain, unclickable text).
    Ticket(Option<usize>),
    /// A `time:` link: its whole label is replaced by the localized time (see
    /// [`LinkFrame::replacement`]), or renders as plain text when the instant is malformed.
    Time,
    Image,
}

#[derive(Debug, Clone)]
struct LinkFrame {
    dest_url: String,
    label_text: String,
    kind: LinkKind,
    /// For a valid `time:` link, the localized time replacing the label; `None` otherwise.
    replacement: Option<String>,
}

struct InlineState<'a> {
    source: &'a str,
    opts: MarkdownOptions<'a>,
    block_base_style: Style,
    heading_style: Option<Style>,
    strong_depth: usize,
    emphasis_depth: usize,
    strike_depth: usize,
    link_stack: Vec<LinkFrame>,
    pieces: Vec<InlinePiece>,
    /// Ticket ids of every `ticket:` link seen so far, indexed by `LinkKind::Ticket`.
    targets: Vec<String>,
    /// Tracks the start/end source byte range of content currently buffered in `pieces`.
    span_start: Option<usize>,
    span_end: Option<usize>,
}

impl<'a> InlineState<'a> {
    fn new(source: &'a str, opts: MarkdownOptions<'a>) -> Self {
        Self {
            source,
            opts,
            block_base_style: opts.base_style,
            heading_style: None,
            strong_depth: 0,
            emphasis_depth: 0,
            strike_depth: 0,
            link_stack: Vec::new(),
            pieces: Vec::new(),
            targets: Vec::new(),
            span_start: None,
            span_end: None,
        }
    }

    fn set_block_base_style(&mut self, style: Style) {
        self.block_base_style = style;
    }

    fn set_heading_style(&mut self, style: Option<Style>) {
        self.heading_style = style;
    }

    fn in_image(&self) -> bool {
        self.link_stack.iter().any(|f| f.kind == LinkKind::Image)
    }

    /// Inside any link label (mentions are never highlighted there).
    fn in_link(&self) -> bool {
        self.link_stack.iter().any(|f| f.kind != LinkKind::Image)
    }

    /// Inside a link label that renders with link styling (not an empty-id ticket link).
    fn in_styled_link(&self) -> bool {
        self.link_stack
            .iter()
            .any(|f| matches!(f.kind, LinkKind::External | LinkKind::Ticket(Some(_))))
    }

    /// The ticket link (target index) the current content belongs to, if any.
    /// Inside the label of a valid `time:` link, whose content is replaced on close and so
    /// renders nothing itself.
    fn suppressing_label(&self) -> bool {
        self.link_stack
            .iter()
            .any(|f| f.kind == LinkKind::Time && f.replacement.is_some())
    }

    fn current_link(&self) -> Option<usize> {
        self.link_stack.iter().rev().find_map(|f| match f.kind {
            LinkKind::Ticket(Some(idx)) => Some(idx),
            _ => None,
        })
    }

    fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    fn record_range(&mut self, range: &Range<usize>) {
        if self.span_start.is_none() {
            self.span_start = Some(range.start);
        }
        self.span_end = Some(range.end);
    }

    fn take_buffered_range(&mut self) -> Option<(usize, usize)> {
        let res = match (self.span_start, self.span_end) {
            (Some(s), Some(e)) => Some((s, e)),
            _ => None,
        };
        self.span_start = None;
        self.span_end = None;
        res
    }

    fn current_style(&self) -> Style {
        let mut style = self.heading_style.unwrap_or(self.block_base_style);
        if self.in_styled_link() {
            style = style.fg(Color::Cyan).add_modifier(Modifier::UNDERLINED);
        }
        if self.strong_depth > 0 {
            style = style.add_modifier(Modifier::BOLD);
            if style.fg == Some(Color::Gray) {
                style = style.fg(Color::White);
            }
        }
        if self.emphasis_depth > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if self.strike_depth > 0 {
            style = style.add_modifier(Modifier::CROSSED_OUT);
            if style.fg.is_none() {
                style = style.fg(Color::DarkGray);
            }
        }
        style
    }

    fn start_inline_tag(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Strong => self.strong_depth += 1,
            Tag::Emphasis => self.emphasis_depth += 1,
            Tag::Strikethrough => self.strike_depth += 1,
            Tag::Link { dest_url, .. } => {
                let mut replacement = None;
                let kind = if has_ticket_scheme(&dest_url) {
                    LinkKind::Ticket(ticket_link_target(&dest_url).map(|id| {
                        self.targets.push(id);
                        self.targets.len() - 1
                    }))
                } else if has_time_scheme(&dest_url) {
                    replacement = time_link_instant(&dest_url)
                        .map(|instant| format_time_link(instant, self.opts.display_tz));
                    LinkKind::Time
                } else {
                    LinkKind::External
                };
                self.link_stack.push(LinkFrame {
                    dest_url: dest_url.into_string(),
                    label_text: String::new(),
                    kind,
                    replacement,
                });
            }
            Tag::Image { dest_url, .. } => {
                self.link_stack.push(LinkFrame {
                    dest_url: dest_url.into_string(),
                    label_text: String::new(),
                    kind: LinkKind::Image,
                    replacement: None,
                });
            }
            _ => {}
        }
    }

    fn end_inline_tag(&mut self, tag_end: TagEnd) {
        match tag_end {
            TagEnd::Strong => self.strong_depth = self.strong_depth.saturating_sub(1),
            TagEnd::Emphasis => self.emphasis_depth = self.emphasis_depth.saturating_sub(1),
            TagEnd::Strikethrough => self.strike_depth = self.strike_depth.saturating_sub(1),
            TagEnd::Link => {
                if let Some(frame) = self.link_stack.pop() {
                    let clean_url = match frame.kind {
                        LinkKind::Ticket(Some(idx)) => self.targets[idx].clone(),
                        LinkKind::Ticket(None) => String::new(),
                        LinkKind::Time => frame.replacement.clone().unwrap_or_default(),
                        LinkKind::External | LinkKind::Image => sanitize_log_line(&frame.dest_url),
                    };
                    let url_trimmed = clean_url.trim();
                    let label_clean = sanitize_log_line(&frame.label_text);
                    let label_trimmed = label_clean.trim();
                    if self.in_image() {
                        if let Some(img) = self
                            .link_stack
                            .iter_mut()
                            .rev()
                            .find(|f| f.kind == LinkKind::Image)
                        {
                            img.label_text.push_str(if label_trimmed.is_empty() {
                                url_trimmed
                            } else {
                                label_trimmed
                            });
                        }
                        return;
                    }
                    if frame.kind == LinkKind::Time {
                        // A valid time link renders as just the localized time in the metadata
                        // style (no suffix, not clickable); a malformed one already rendered
                        // its label as plain text.
                        if let Some(time) = frame.replacement.as_deref() {
                            let style = self.current_style().fg(Color::DarkGray);
                            self.push_literal_link(time, style, None);
                        }
                    } else if let LinkKind::Ticket(target) = frame.kind {
                        // Ticket links render as just their label (no ` (ticket:…)` suffix);
                        // an empty label falls back to the id.
                        if label_trimmed.is_empty()
                            && let Some(idx) = target
                        {
                            let link_style = self
                                .current_style()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::UNDERLINED);
                            self.push_literal_link(url_trimmed, link_style, Some(idx));
                        }
                    } else if label_trimmed.is_empty() && !url_trimmed.is_empty() {
                        let link_style = self
                            .current_style()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::UNDERLINED);
                        self.push_literal(url_trimmed, link_style);
                    } else if !url_trimmed.is_empty()
                        && label_trimmed != url_trimmed
                        && url_trimmed != format!("mailto:{label_trimmed}")
                    {
                        self.push_literal(
                            &format!(" ({url_trimmed})"),
                            Style::default().fg(Color::DarkGray),
                        );
                    }
                }
            }
            TagEnd::Image => {
                if let Some(frame) = self.link_stack.pop() {
                    let alt_clean = sanitize_log_line(&frame.label_text);
                    let alt = alt_clean.trim();
                    let url_clean = sanitize_log_line(&frame.dest_url);
                    let url = url_clean.trim();
                    let tag = if alt.is_empty() {
                        "[image]".to_string()
                    } else {
                        format!("[image: {alt}]")
                    };
                    if let Some(outer) = self.link_stack.last_mut() {
                        outer.label_text.push_str(&tag);
                    }
                    if !self.in_image() {
                        let dim = Style::default().fg(Color::DarkGray);
                        self.push_literal(&tag, dim);
                        if !url.is_empty() && url != alt {
                            self.push_literal(&format!(" ({url})"), dim);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn push_text(&mut self, text: &str, range: Range<usize>) {
        self.record_range(&range);
        if let Some(frame) = self.link_stack.last_mut() {
            frame.label_text.push_str(text);
        }
        if self.in_image() || self.suppressing_label() {
            return;
        }
        let exact_source_range = self
            .source
            .get(range.clone())
            .filter(|&slice| slice == text)
            .map(|_| range);
        let style = self.current_style();
        let scan_mentions = !self.in_link();
        self.pieces.push(InlinePiece::Text {
            text: text.to_string(),
            style,
            exact_source_range,
            scan_mentions,
            link: self.current_link(),
        });
    }

    fn push_code(&mut self, code: &str) {
        if let Some(frame) = self.link_stack.last_mut() {
            frame.label_text.push_str(code);
        }
        if self.in_image() || self.suppressing_label() {
            return;
        }
        let cur = self.current_style();
        let mut code_style = Style::default().fg(Color::Yellow);
        for m in [
            Modifier::BOLD,
            Modifier::ITALIC,
            Modifier::CROSSED_OUT,
            Modifier::UNDERLINED,
        ] {
            if cur.add_modifier.contains(m) {
                code_style = code_style.add_modifier(m);
            }
        }
        self.pieces.push(InlinePiece::Literal {
            text: code.to_string(),
            style: code_style,
            link: self.current_link(),
        });
    }

    fn push_literal(&mut self, text: &str, style: Style) {
        self.push_literal_link(text, style, self.current_link());
    }

    fn push_literal_link(&mut self, text: &str, style: Style, link: Option<usize>) {
        if text.is_empty() || self.suppressing_label() {
            return;
        }
        self.pieces.push(InlinePiece::Literal {
            text: text.to_string(),
            style,
            link,
        });
    }

    fn take_spans(&mut self) -> Vec<TaggedSpan> {
        let pieces = std::mem::take(&mut self.pieces);
        let _ = self.take_buffered_range();
        resolve_inline_pieces(pieces, self.source, self.opts.allowed_mentions)
    }

    fn finish(mut self) -> Vec<TaggedSpan> {
        self.take_spans()
    }
}

fn resolve_inline_pieces(
    pieces: Vec<InlinePiece>,
    source: &str,
    allowed_mentions: Option<&[String]>,
) -> Vec<TaggedSpan> {
    if pieces.is_empty() {
        return Vec::new();
    }

    // Step 1: Coalesce adjacent `Text` pieces with matching `(style, scan_mentions)`
    // before sanitizing so escape sequences split across events (e.g. `&#x1b;[31m`)
    // and mentions split on `_` (e.g. `@foo_bar`) are handled cleanly as one run.
    let mut segments: Vec<SanitizedSegment> = Vec::with_capacity(pieces.len());
    let mut idx = 0usize;
    while idx < pieces.len() {
        match &pieces[idx] {
            InlinePiece::Literal { text, style, link } => {
                let clean = sanitize_log_line(text);
                if !clean.is_empty() {
                    segments.push(SanitizedSegment {
                        text: clean,
                        style: *style,
                        char_src_offsets: Vec::new(),
                        scan_mentions: false,
                        link: *link,
                    });
                }
                idx += 1;
            }
            InlinePiece::Text {
                style,
                scan_mentions,
                link,
                ..
            } => {
                let run_style = *style;
                let run_scan = *scan_mentions;
                let run_link = *link;
                let mut raw_chars: Vec<(char, Option<usize>)> = Vec::new();
                while idx < pieces.len() {
                    match &pieces[idx] {
                        InlinePiece::Text {
                            text,
                            style: s,
                            exact_source_range,
                            scan_mentions: sm,
                            link: l,
                        } if *s == run_style && *sm == run_scan && *l == run_link => {
                            if let Some(r) = exact_source_range {
                                for (byte_i, ch) in text.char_indices() {
                                    raw_chars.push((ch, Some(r.start + byte_i)));
                                }
                            } else {
                                for ch in text.chars() {
                                    raw_chars.push((ch, None));
                                }
                            }
                            idx += 1;
                        }
                        _ => break,
                    }
                }
                let (clean, offsets) = sanitize_chars_with_offsets(&raw_chars);
                if !clean.is_empty() {
                    segments.push(SanitizedSegment {
                        text: clean,
                        style: run_style,
                        char_src_offsets: if run_scan { offsets } else { Vec::new() },
                        scan_mentions: run_scan,
                        link: run_link,
                    });
                }
            }
        }
    }

    // Step 2: Emit spans with Board-parity `@mention` highlighting across span boundaries.
    let mut out: Vec<TaggedSpan> = Vec::new();
    for (seg_idx, seg) in segments.iter().enumerate() {
        if !seg.scan_mentions || !seg.text.contains('@') {
            push_merged_tagged(&mut out, &seg.text, seg.style, seg.link);
            continue;
        }

        let mut mention_style = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
        for m in [Modifier::ITALIC, Modifier::CROSSED_OUT] {
            if seg.style.add_modifier.contains(m) {
                mention_style = mention_style.add_modifier(m);
            }
        }

        // Build byte -> char_idx lookup for this segment.
        let char_positions: Vec<(usize, char)> = seg.text.char_indices().collect();
        let mut ci = 0usize;
        while ci < char_positions.len() {
            let (start_byte, ch) = char_positions[ci];
            if ch.is_whitespace() {
                ci += 1;
                while ci < char_positions.len() && char_positions[ci].1.is_whitespace() {
                    ci += 1;
                }
                let end_byte = char_positions
                    .get(ci)
                    .map(|&(b, _)| b)
                    .unwrap_or(seg.text.len());
                push_merged_tagged(
                    &mut out,
                    &seg.text[start_byte..end_byte],
                    seg.style,
                    seg.link,
                );
            } else {
                let tok_char_start = ci;
                ci += 1;
                while ci < char_positions.len() && !char_positions[ci].1.is_whitespace() {
                    ci += 1;
                }
                let tok_char_end = ci;
                let end_byte = char_positions
                    .get(ci)
                    .map(|&(b, _)| b)
                    .unwrap_or(seg.text.len());
                let token = &seg.text[start_byte..end_byte];

                let left_char = if tok_char_start > 0 {
                    None
                } else {
                    prev_rendered_char(&segments, seg_idx)
                };
                let right_char = if tok_char_end < char_positions.len() {
                    None
                } else {
                    next_rendered_char(&segments, seg_idx)
                };

                let rendered_bounds_ok = left_char
                    .is_none_or(|c| c.is_whitespace() || is_mention_trim_punct(c))
                    && right_char.is_none_or(|c| c.is_whitespace() || is_mention_trim_punct(c));

                if rendered_bounds_ok
                    && let Some((rel_range, handle)) = extract_mention_token(token)
                    && allowed_mentions.is_none_or(|allowed| allowed.iter().any(|m| m == handle))
                    && raw_source_mention_matches(
                        source,
                        token,
                        &rel_range,
                        handle,
                        &seg.char_src_offsets[tok_char_start..tok_char_end],
                    )
                {
                    if rel_range.start > 0 {
                        push_merged_tagged(
                            &mut out,
                            &token[..rel_range.start],
                            seg.style,
                            seg.link,
                        );
                    }
                    push_merged_tagged(
                        &mut out,
                        &token[rel_range.start..rel_range.end],
                        mention_style,
                        seg.link,
                    );
                    if rel_range.end < token.len() {
                        push_merged_tagged(&mut out, &token[rel_range.end..], seg.style, seg.link);
                    }
                } else {
                    push_merged_tagged(&mut out, token, seg.style, seg.link);
                }
            }
        }
    }

    out
}

fn prev_rendered_char(segments: &[SanitizedSegment], seg_idx: usize) -> Option<char> {
    segments[..seg_idx]
        .iter()
        .rev()
        .find_map(|s| s.text.chars().next_back())
}

fn next_rendered_char(segments: &[SanitizedSegment], seg_idx: usize) -> Option<char> {
    segments
        .get(seg_idx + 1..)
        .unwrap_or(&[])
        .iter()
        .find_map(|s| s.text.chars().next())
}

/// Verifies that the candidate `@handle` inside `token` corresponds to an exact,
/// whitespace-delimited Board-routable token in `source` (rejecting non-routed
/// tokens such as `**@lead**`, `foo**@user**`, `\@lead`, and `&#64;user`).
fn raw_source_mention_matches(
    source: &str,
    token: &str,
    rel_range: &Range<usize>,
    handle: &str,
    tok_char_offsets: &[Option<usize>],
) -> bool {
    let at_slice = &token[rel_range.clone()];
    let mut start_char_i = None;
    let mut end_char_i = 0usize;
    for (ci, (bi, _)) in token.char_indices().enumerate() {
        if bi == rel_range.start {
            start_char_i = Some(ci);
        }
        if bi < rel_range.end {
            end_char_i = ci + 1;
        }
    }
    let Some(start_ci) = start_char_i else {
        return false;
    };
    let slice_offsets = &tok_char_offsets[start_ci..end_char_i];
    if slice_offsets.is_empty() {
        return false;
    }
    let Some(src_start) = slice_offsets[0] else {
        return false;
    };

    // Every character of `@handle` must come directly and contiguously from `source`.
    let mut expected_byte = src_start;
    for (&off, ch) in slice_offsets.iter().zip(at_slice.chars()) {
        if off != Some(expected_byte) {
            return false;
        }
        expected_byte += ch.len_utf8();
    }
    let src_end = expected_byte;
    if source.get(src_start..src_end) != Some(at_slice) {
        return false;
    }

    // Expand outward in `source` to the enclosing whitespace-delimited raw token.
    // Stop left expansion after line-leading blockquote `>` markers (matching
    // `Board::strip_markdown_code` where `>@lead` routes `@lead`).
    let mut raw_start = src_start;
    for (bi, ch) in source[..src_start].char_indices().rev() {
        if ch.is_whitespace() {
            break;
        }
        if ch == '>' && is_line_leading_blockquote_marker(source, bi) {
            break;
        }
        raw_start = bi;
    }

    let mut raw_end = src_end;
    for (rel_bi, ch) in source[src_end..].char_indices() {
        if ch.is_whitespace() {
            break;
        }
        raw_end = src_end + rel_bi + ch.len_utf8();
    }

    let raw_token = &source[raw_start..raw_end];
    let Some((raw_rel, raw_handle)) = extract_mention_token(raw_token) else {
        return false;
    };
    raw_handle == handle
        && raw_start + raw_rel.start == src_start
        && raw_start + raw_rel.end == src_end
}

fn is_line_leading_blockquote_marker(source: &str, gt_byte: usize) -> bool {
    let line_start = source[..gt_byte].rfind('\n').map_or(0, |i| i + 1);
    source[line_start..gt_byte]
        .chars()
        .all(|c| matches!(c, ' ' | '\t' | '>'))
}

#[derive(Debug, Clone, Default)]
struct BlockFlow {
    has_emitted: bool,
    last_block_start: usize,
    last_block_end: Option<usize>,
    last_was_heading: bool,
}

#[derive(Debug, Clone)]
enum ContainerFrame {
    BlockQuote {
        depth: usize,
    },
    ListItem {
        marker: Span<'static>,
        indent_width: usize,
        marker_emitted: bool,
    },
}

#[derive(Debug, Clone)]
struct ListState {
    ordered: bool,
    next_num: u64,
}

#[derive(Debug, Clone, Default)]
struct TableBuffer {
    alignments: Vec<Alignment>,
    header: Vec<Vec<TaggedSpan>>,
    rows: Vec<Vec<Vec<TaggedSpan>>>,
    in_head: bool,
    current_row: Vec<Vec<TaggedSpan>>,
}

struct BlockRenderer<'a> {
    source: &'a str,
    base_indent: String,
    available_width: usize,
    base_style: Style,
    block_style: BlockStyle,
    rows: RowBuf,
    inline: InlineState<'a>,
    containers: Vec<ContainerFrame>,
    list_stack: Vec<ListState>,
    flow_stack: Vec<BlockFlow>,
    in_paragraph: bool,
    in_heading: bool,
    in_code_block: bool,
    code_lang: String,
    code_buf: String,
    in_html_block: bool,
    html_buf: String,
    table: Option<TableBuffer>,
}

impl<'a> BlockRenderer<'a> {
    fn new(
        source: &'a str,
        base_indent: &str,
        available_width: usize,
        opts: MarkdownOptions<'a>,
        block_style: BlockStyle,
    ) -> Self {
        Self {
            source,
            base_indent: sanitize_log_line(base_indent),
            available_width,
            base_style: opts.base_style,
            block_style,
            rows: RowBuf::default(),
            inline: InlineState::new(source, opts),
            containers: Vec::new(),
            list_stack: Vec::new(),
            flow_stack: vec![BlockFlow::default()],
            in_paragraph: false,
            in_heading: false,
            in_code_block: false,
            code_lang: String::new(),
            code_buf: String::new(),
            in_html_block: false,
            html_buf: String::new(),
            table: None,
        }
    }

    /// Width of the message base indent: the part of every row's prefix that is never
    /// copied. Container prefixes on a logical line's first row (list markers, quote bars)
    /// sit after it and are copied as rendered.
    fn base_gutter(&self) -> usize {
        Span::raw(self.base_indent.as_str()).width()
    }

    fn blockquote_depth(&self) -> usize {
        self.containers
            .iter()
            .filter(|c| matches!(c, ContainerFrame::BlockQuote { .. }))
            .count()
    }

    fn sync_block_base_style(&mut self) {
        if self.blockquote_depth() > 0 {
            self.inline.set_block_base_style(
                Style::default()
                    .fg(Color::Gray)
                    .add_modifier(Modifier::ITALIC),
            );
        } else {
            self.inline.set_block_base_style(self.base_style);
        }
    }

    fn maybe_emit_block_separator(&mut self, next_start: usize) {
        let Some(flow) = self.flow_stack.last() else {
            return;
        };
        if !flow.has_emitted || flow.last_was_heading {
            return;
        }
        let Some(prev_end) = flow.last_block_end else {
            return;
        };
        if has_blank_line_between(
            self.source,
            flow.last_block_start,
            prev_end,
            next_start,
            self.blockquote_depth() > 0,
        ) {
            self.emit_blank_separator_line();
        }
    }

    fn emit_blank_separator_line(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        let last_bq_idx = self
            .containers
            .iter()
            .rposition(|c| matches!(c, ContainerFrame::BlockQuote { .. }));
        let Some(bq_idx) = last_bq_idx else {
            self.rows.push_hard(Line::from(""), 0);
            return;
        };

        let mut spans = Vec::new();
        if !self.base_indent.is_empty() {
            spans.push(Span::raw(self.base_indent.clone()));
        }
        for (i, frame) in self.containers[..=bq_idx].iter().enumerate() {
            match frame {
                ContainerFrame::BlockQuote { depth } => {
                    let bar = if i == bq_idx { "▎" } else { "▎ " };
                    let color = if *depth == 0 {
                        Color::Cyan
                    } else {
                        Color::DarkGray
                    };
                    spans.push(Span::styled(bar, Style::default().fg(color)));
                }
                ContainerFrame::ListItem { indent_width, .. } => {
                    spans.push(Span::raw(" ".repeat(*indent_width)));
                }
            }
        }
        let clamped = clamp_prefix_spans(spans, self.available_width);
        let gutter = self.base_gutter();
        self.rows.push_hard(Line::from(clamped), gutter);
    }

    fn mark_block_finished(&mut self, start: usize, end: usize, was_heading: bool) {
        if let Some(flow) = self.flow_stack.last_mut() {
            flow.has_emitted = true;
            flow.last_block_start = start;
            flow.last_block_end = Some(end);
            flow.last_was_heading = was_heading;
        }
    }

    fn build_prefixes(
        &mut self,
        extra_bar: Option<Span<'static>>,
    ) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
        let mut first = Vec::new();
        let mut cont = Vec::new();
        if !self.base_indent.is_empty() {
            first.push(Span::raw(self.base_indent.clone()));
            cont.push(Span::raw(self.base_indent.clone()));
        }
        for frame in &mut self.containers {
            match frame {
                ContainerFrame::BlockQuote { depth } => {
                    let color = if *depth == 0 {
                        Color::Cyan
                    } else {
                        Color::DarkGray
                    };
                    let bar = Span::styled("▎ ", Style::default().fg(color));
                    first.push(bar.clone());
                    cont.push(bar);
                }
                ContainerFrame::ListItem {
                    marker,
                    indent_width,
                    marker_emitted,
                } => {
                    let pad = Span::raw(" ".repeat(*indent_width));
                    if !*marker_emitted {
                        first.push(marker.clone());
                        cont.push(pad);
                        *marker_emitted = true;
                    } else {
                        first.push(pad.clone());
                        cont.push(pad);
                    }
                }
            }
        }
        if let Some(bar) = extra_bar {
            first.push(bar.clone());
            cont.push(bar);
        }
        (first, cont)
    }

    /// Appends wrapped rows, shifting their link segments to absolute line indices.
    fn extend_wrapped(&mut self, wrapped: WrappedRows) {
        self.rows.extend_wrapped(wrapped);
    }

    fn flush_inline_line(&mut self, force_if_empty: bool) {
        if self.inline.is_empty() && !force_if_empty {
            return;
        }
        let buffered_range = self.inline.take_buffered_range();
        let spans = self.inline.take_spans();
        if spans.is_empty() && !force_if_empty {
            return;
        }
        let (first_prefix, cont_prefix) = self.build_prefixes(None);
        let wrapped = wrap_tagged_impl(
            spans,
            first_prefix,
            cont_prefix,
            self.available_width,
            false,
            self.base_gutter(),
        );
        self.extend_wrapped(wrapped);

        if !self.in_paragraph
            && !self.in_heading
            && let Some((s, e)) = buffered_range
        {
            self.mark_block_finished(s, e, false);
        }
    }

    fn handle_event(&mut self, event: Event<'_>, range: Range<usize>) {
        if self.in_code_block {
            match event {
                Event::Text(text) | Event::Html(text) => self.code_buf.push_str(text.as_ref()),
                Event::End(TagEnd::CodeBlock) => self.finish_code_block(range),
                _ => {}
            }
            return;
        }

        if self.in_html_block {
            match event {
                Event::Html(html) | Event::Text(html) => self.html_buf.push_str(html.as_ref()),
                Event::End(TagEnd::HtmlBlock) => self.finish_html_block(range),
                _ => {}
            }
            return;
        }

        match event {
            Event::Start(tag) => self.handle_start(tag, range),
            Event::End(tag_end) => self.handle_end(tag_end, range),
            Event::Text(text) => self.inline.push_text(text.as_ref(), range),
            Event::Code(code) => {
                self.inline.record_range(&range);
                self.inline.push_code(code.as_ref());
            }
            Event::InlineHtml(html) => self.inline.push_text(html.as_ref(), range),
            Event::Html(html) => {
                self.maybe_emit_block_separator(range.start);
                self.emit_literal_html_lines(html.as_ref());
                self.mark_block_finished(range.start, range.end, false);
            }
            Event::SoftBreak | Event::HardBreak => {
                if self.inline.suppressing_label() {
                    // Inside a valid `time:` label, which is replaced whole on close.
                } else if self.table.is_some() {
                    self.inline.push_literal(" ", self.inline.current_style());
                } else {
                    self.flush_inline_line(false);
                }
            }
            Event::Rule => {
                self.flush_inline_line(false);
                self.maybe_emit_block_separator(range.start);
                self.emit_horizontal_rule();
                self.mark_block_finished(range.start, range.end, false);
            }
            Event::TaskListMarker(checked) => {
                self.apply_task_list_marker(checked);
            }
            Event::FootnoteReference(label) => {
                self.inline.push_text(&format!("[^{label}]"), range);
            }
            Event::InlineMath(m) | Event::DisplayMath(m) => {
                self.inline.push_text(m.as_ref(), range);
            }
        }
    }

    fn handle_start(&mut self, tag: Tag<'_>, range: Range<usize>) {
        match tag {
            Tag::Paragraph => {
                self.flush_inline_line(false);
                self.maybe_emit_block_separator(range.start);
                self.in_paragraph = true;
            }
            Tag::Heading { level, .. } => {
                self.flush_inline_line(false);
                self.maybe_emit_block_separator(range.start);
                self.in_heading = true;
                self.inline.set_heading_style(Some(heading_style(level)));
            }
            Tag::BlockQuote(_) => {
                self.flush_inline_line(false);
                self.maybe_emit_block_separator(range.start);
                let depth = self.blockquote_depth();
                self.containers.push(ContainerFrame::BlockQuote { depth });
                self.flow_stack.push(BlockFlow::default());
                self.sync_block_base_style();
            }
            Tag::CodeBlock(kind) => {
                self.flush_inline_line(false);
                self.maybe_emit_block_separator(range.start);
                self.in_code_block = true;
                self.code_buf.clear();
                self.code_lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        let first_tok = info.split_whitespace().next().unwrap_or("");
                        sanitize_log_line(first_tok)
                    }
                    CodeBlockKind::Indented => String::new(),
                };
            }
            Tag::HtmlBlock => {
                self.flush_inline_line(false);
                self.maybe_emit_block_separator(range.start);
                self.in_html_block = true;
                self.html_buf.clear();
            }
            Tag::List(start_num) => {
                self.flush_inline_line(false);
                self.maybe_emit_block_separator(range.start);
                self.list_stack.push(ListState {
                    ordered: start_num.is_some(),
                    next_num: start_num.unwrap_or(1),
                });
                self.flow_stack.push(BlockFlow::default());
            }
            Tag::Item => {
                self.flush_inline_line(false);
                self.maybe_emit_block_separator(range.start);
                let marker = if let Some(list) = self.list_stack.last_mut() {
                    if list.ordered {
                        let n = list.next_num;
                        list.next_num = list.next_num.saturating_add(1);
                        Span::styled(format!("{n}. "), self.block_style.ordered_marker)
                    } else {
                        Span::styled("• ", self.block_style.bullet_marker)
                    }
                } else {
                    Span::styled("• ", self.block_style.bullet_marker)
                };
                let indent_width = marker.width();
                self.containers.push(ContainerFrame::ListItem {
                    marker,
                    indent_width,
                    marker_emitted: false,
                });
                self.flow_stack.push(BlockFlow::default());
            }
            Tag::Table(alignments) => {
                self.flush_inline_line(false);
                self.maybe_emit_block_separator(range.start);
                self.table = Some(TableBuffer {
                    alignments,
                    header: Vec::new(),
                    rows: Vec::new(),
                    in_head: false,
                    current_row: Vec::new(),
                });
            }
            Tag::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.in_head = true;
                    table.current_row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    table.current_row.clear();
                }
            }
            Tag::TableCell => {
                // Start fresh cell inline buffer.
                let _ = self.inline.take_spans();
            }
            Tag::Strong
            | Tag::Emphasis
            | Tag::Strikethrough
            | Tag::Link { .. }
            | Tag::Image { .. } => {
                self.inline.start_inline_tag(tag);
            }
            _ => {}
        }
    }

    fn handle_end(&mut self, tag_end: TagEnd, range: Range<usize>) {
        match tag_end {
            TagEnd::Paragraph => {
                self.flush_inline_line(false);
                self.in_paragraph = false;
                self.mark_block_finished(range.start, range.end, false);
            }
            TagEnd::Heading(_) => {
                self.flush_inline_line(false);
                self.in_heading = false;
                self.inline.set_heading_style(None);
                self.mark_block_finished(range.start, range.end, true);
            }
            TagEnd::BlockQuote(_) => {
                self.flush_inline_line(false);
                self.flow_stack.pop();
                if let Some(pos) = self
                    .containers
                    .iter()
                    .rposition(|c| matches!(c, ContainerFrame::BlockQuote { .. }))
                {
                    self.containers.remove(pos);
                }
                self.sync_block_base_style();
                self.mark_block_finished(range.start, range.end, false);
            }
            TagEnd::List(_) => {
                self.flush_inline_line(false);
                self.flow_stack.pop();
                self.list_stack.pop();
                self.mark_block_finished(range.start, range.end, false);
            }
            TagEnd::Item => {
                self.flush_inline_line(false);
                // If an item was completely empty, emit its marker line so bullets aren't lost.
                let unemitted = matches!(
                    self.containers.last(),
                    Some(ContainerFrame::ListItem {
                        marker_emitted: false,
                        ..
                    })
                );
                if unemitted {
                    let (first_prefix, _) = self.build_prefixes(None);
                    let clamped = clamp_prefix_spans(first_prefix, self.available_width);
                    let gutter = self.base_gutter();
                    self.rows.push_hard(Line::from(clamped), gutter);
                }
                self.flow_stack.pop();
                if let Some(pos) = self
                    .containers
                    .iter()
                    .rposition(|c| matches!(c, ContainerFrame::ListItem { .. }))
                {
                    self.containers.remove(pos);
                }
                self.mark_block_finished(range.start, range.end, false);
            }
            TagEnd::TableCell => {
                let cell_spans = self.inline.take_spans();
                if let Some(table) = self.table.as_mut() {
                    if table.in_head {
                        table.header.push(cell_spans);
                    } else {
                        table.current_row.push(cell_spans);
                    }
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = self.table.as_mut()
                    && !table.in_head
                {
                    let row = std::mem::take(&mut table.current_row);
                    table.rows.push(row);
                }
            }
            TagEnd::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.in_head = false;
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.emit_table(table);
                    self.mark_block_finished(range.start, range.end, false);
                }
            }
            TagEnd::Strong
            | TagEnd::Emphasis
            | TagEnd::Strikethrough
            | TagEnd::Link
            | TagEnd::Image => {
                self.inline.end_inline_tag(tag_end);
            }
            _ => {}
        }
    }

    fn apply_task_list_marker(&mut self, checked: bool) {
        let marker = if checked {
            Span::styled(
                "[x] ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled("[ ] ", Style::default().fg(Color::DarkGray))
        };
        let width = marker.width();
        if let Some(ContainerFrame::ListItem {
            marker: item_marker,
            indent_width,
            marker_emitted,
        }) = self
            .containers
            .iter_mut()
            .rev()
            .find(|c| matches!(c, ContainerFrame::ListItem { .. }))
            && !*marker_emitted
        {
            *item_marker = marker;
            *indent_width = width;
        }
    }

    fn finish_code_block(&mut self, range: Range<usize>) {
        self.in_code_block = false;
        let lang = std::mem::take(&mut self.code_lang);
        let raw = std::mem::take(&mut self.code_buf);
        let bar = Span::styled("│ ", Style::default().fg(Color::DarkGray));

        // Code rows never copy their prefix (indent, container padding and the `│ ` bar).
        if !lang.is_empty() {
            let (first_prefix, cont_prefix) = self.build_prefixes(Some(bar.clone()));
            let gutter = spans_width(&first_prefix);
            let lang_span = Span::styled(
                lang,
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            );
            self.extend_wrapped(wrap_styled_spans(
                vec![lang_span],
                first_prefix,
                cont_prefix,
                self.available_width,
                false,
                gutter,
            ));
        }

        let body = raw.strip_suffix('\n').unwrap_or(&raw);
        let body = body.strip_suffix('\r').unwrap_or(body);

        if body.is_empty() {
            if self.rows.is_empty()
                || matches!(
                    self.containers.last(),
                    Some(ContainerFrame::ListItem {
                        marker_emitted: false,
                        ..
                    })
                )
            {
                let (first_prefix, _) = self.build_prefixes(Some(bar));
                let gutter = spans_width(&first_prefix);
                self.rows.push_hard(
                    Line::from(clamp_prefix_spans(first_prefix, self.available_width)),
                    gutter,
                );
            }
        } else {
            let code_style = Style::default().fg(Color::Yellow);
            for raw_line in body.split('\n') {
                let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                let clean = sanitize_log_line(raw_line);
                let (first_prefix, cont_prefix) = self.build_prefixes(Some(bar.clone()));
                let gutter = spans_width(&first_prefix);
                if clean.trim().is_empty() {
                    // Empty code line: emit bar without trailing spaces.
                    let mut p = first_prefix;
                    if let Some(last) = p.last_mut()
                        && last.content == "│ "
                    {
                        last.content = "│".into();
                    }
                    self.rows.push_hard(
                        Line::from(clamp_prefix_spans(p, self.available_width)),
                        gutter,
                    );
                } else {
                    self.extend_wrapped(wrap_styled_spans(
                        vec![Span::styled(clean, code_style)],
                        first_prefix,
                        cont_prefix,
                        self.available_width,
                        true,
                        gutter,
                    ));
                }
            }
        }

        self.mark_block_finished(range.start, range.end, false);
    }

    fn finish_html_block(&mut self, range: Range<usize>) {
        self.in_html_block = false;
        let raw = std::mem::take(&mut self.html_buf);
        self.emit_literal_html_lines(&raw);
        self.mark_block_finished(range.start, range.end, false);
    }

    fn emit_literal_html_lines(&mut self, raw: &str) {
        let body = raw.strip_suffix('\n').unwrap_or(raw);
        let body = body.strip_suffix('\r').unwrap_or(body);
        let style = self.inline.current_style();
        for raw_line in body.split('\n') {
            let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let clean = sanitize_log_line(raw_line);
            if clean.is_empty() {
                self.emit_blank_separator_line();
            } else {
                let (first_prefix, cont_prefix) = self.build_prefixes(None);
                let gutter = self.base_gutter();
                self.extend_wrapped(wrap_styled_spans(
                    vec![Span::styled(clean, style)],
                    first_prefix,
                    cont_prefix,
                    self.available_width,
                    false,
                    gutter,
                ));
            }
        }
    }

    fn emit_horizontal_rule(&mut self) {
        let (first_prefix, _) = self.build_prefixes(None);
        let max_prefix = self.available_width.saturating_sub(1);
        let prefix = clamp_prefix_spans(first_prefix, max_prefix);
        let prefix_w = spans_width(&prefix);
        let rule_w = self.available_width.saturating_sub(prefix_w).max(1);
        let mut spans = prefix;
        spans.push(Span::styled(
            "─".repeat(rule_w),
            Style::default().fg(Color::DarkGray),
        ));
        let gutter = self.base_gutter();
        self.rows.push_hard(Line::from(spans), gutter);
    }

    fn emit_table(&mut self, mut table: TableBuffer) {
        let num_cols = table
            .alignments
            .len()
            .max(table.header.len())
            .max(table.rows.iter().map(Vec::len).max().unwrap_or(0));
        if num_cols == 0 {
            return;
        }

        table.alignments.resize(num_cols, Alignment::None);
        table.header.resize_with(num_cols, Vec::new);
        for row in &mut table.rows {
            row.resize_with(num_cols, Vec::new);
        }

        let (raw_first_prefix, raw_cont_prefix) = self.build_prefixes(None);
        let max_prefix = self.available_width.saturating_sub(4);
        let first_prefix = clamp_prefix_spans(raw_first_prefix, max_prefix);
        let cont_prefix = clamp_prefix_spans(raw_cont_prefix, max_prefix);
        let prefix_w = spans_width(&first_prefix).max(spans_width(&cont_prefix));
        let avail = self.available_width.saturating_sub(prefix_w);

        let wide_sep_total = 3 * num_cols.saturating_sub(1);
        let compact_sep_total = num_cols.saturating_sub(1);

        let (sep_str, rule_sep_str, sep_w) = if avail >= num_cols + wide_sep_total {
            (" │ ", "─┼─", 3usize)
        } else if avail >= num_cols + compact_sep_total {
            ("│", "┼", 1usize)
        } else {
            // Ultra-narrow fallback: render each row as wrapped key-value / pipe-joined lines.
            self.emit_table_narrow_fallback(&table, first_prefix, cont_prefix);
            return;
        };

        let content_budget = avail - sep_w * num_cols.saturating_sub(1);

        // Compute natural column widths (>= 1).
        let mut col_widths = vec![1usize; num_cols];
        for (c, cell) in table.header.iter().enumerate() {
            col_widths[c] = col_widths[c].max(tagged_width(cell));
        }
        for row in &table.rows {
            for (c, cell) in row.iter().enumerate() {
                col_widths[c] = col_widths[c].max(tagged_width(cell));
            }
        }

        // Shrink widest columns first until everything fits `content_budget`.
        let mut total_w: usize = col_widths.iter().sum();
        while total_w > content_budget {
            let mut widest_idx = 0usize;
            let mut widest_val = 0usize;
            for (c, &w) in col_widths.iter().enumerate() {
                if w >= widest_val {
                    widest_val = w;
                    widest_idx = c;
                }
            }
            if widest_val <= 1 {
                break;
            }
            col_widths[widest_idx] -= 1;
            total_w -= 1;
        }

        let mut is_first_table_line = true;
        let gutter = self.base_gutter();
        let emit_row = |out: &mut RowBuf,
                        is_first_line: &mut bool,
                        cells: &[Vec<TaggedSpan>],
                        is_header: bool| {
            let wrapped_cols: Vec<Vec<Vec<TaggedSpan>>> = cells
                .iter()
                .enumerate()
                .map(|(c, cell)| {
                    let styled_cell: Vec<TaggedSpan> = if is_header {
                        cell.iter()
                            .map(|t| TaggedSpan {
                                span: Span::styled(
                                    t.span.content.clone(),
                                    t.span.style.add_modifier(Modifier::BOLD),
                                ),
                                link: t.link,
                            })
                            .collect()
                    } else {
                        cell.clone()
                    };
                    wrap_styled_spans_inner(styled_cell, col_widths[c], col_widths[c], false)
                        .into_iter()
                        .map(|row| row.spans)
                        .collect()
                })
                .collect();

            let row_height = wrapped_cols.iter().map(Vec::len).max().unwrap_or(1).max(1);
            let sep_style = Style::default().fg(Color::DarkGray);

            for sub_y in 0..row_height {
                let prefix = if *is_first_line {
                    *is_first_line = false;
                    first_prefix.clone()
                } else {
                    cont_prefix.clone()
                };
                let mut line_spans: Vec<TaggedSpan> =
                    prefix.into_iter().map(TaggedSpan::plain).collect();

                for c in 0..num_cols {
                    if c > 0 {
                        line_spans.push(TaggedSpan::plain(Span::styled(sep_str, sep_style)));
                    }
                    let cell_line = wrapped_cols[c].get(sub_y).cloned().unwrap_or_default();
                    let w = tagged_width(&cell_line);
                    let pad = col_widths[c].saturating_sub(w);
                    let (left_pad, right_pad) = match table.alignments[c] {
                        Alignment::Right => (pad, 0),
                        Alignment::Center => (pad / 2, pad - pad / 2),
                        Alignment::Left | Alignment::None => (0, pad),
                    };
                    if left_pad > 0 {
                        line_spans.push(TaggedSpan::plain(Span::raw(" ".repeat(left_pad))));
                    }
                    line_spans.extend(cell_line);
                    if right_pad > 0 {
                        line_spans.push(TaggedSpan::plain(Span::raw(" ".repeat(right_pad))));
                    }
                }
                let line_idx = out.len();
                push_row_link_segs(&line_spans, 0, line_idx, &mut out.links);
                out.push_hard(
                    Line::from(line_spans.into_iter().map(|t| t.span).collect::<Vec<_>>()),
                    gutter,
                );
            }
        };

        // Header row
        emit_row(
            &mut self.rows,
            &mut is_first_table_line,
            &table.header,
            true,
        );

        // Header underline row (`───┼───`)
        let mut rule_spans = if is_first_table_line {
            is_first_table_line = false;
            first_prefix.clone()
        } else {
            cont_prefix.clone()
        };
        let mut rule = String::new();
        for (c, &w) in col_widths.iter().enumerate() {
            if c > 0 {
                rule.push_str(rule_sep_str);
            }
            rule.push_str(&"─".repeat(w));
        }
        rule_spans.push(Span::styled(rule, Style::default().fg(Color::DarkGray)));
        self.rows.push_hard(Line::from(rule_spans), gutter);

        // Body rows
        for row in &table.rows {
            emit_row(&mut self.rows, &mut is_first_table_line, row, false);
        }
    }

    fn emit_table_narrow_fallback(
        &mut self,
        table: &TableBuffer,
        first_prefix: Vec<Span<'static>>,
        cont_prefix: Vec<Span<'static>>,
    ) {
        let mut used_first = false;
        let all_rows =
            std::iter::once((&table.header, true)).chain(table.rows.iter().map(|r| (r, false)));

        for (row, is_header) in all_rows {
            let mut combined: Vec<TaggedSpan> = Vec::new();
            for (c, cell) in row.iter().enumerate() {
                if c > 0 {
                    combined.push(TaggedSpan::plain(Span::styled(
                        " | ",
                        Style::default().fg(Color::DarkGray),
                    )));
                }
                for t in cell {
                    let st = if is_header {
                        t.span.style.add_modifier(Modifier::BOLD)
                    } else {
                        t.span.style
                    };
                    push_merged_tagged(&mut combined, t.span.content.as_ref(), st, t.link);
                }
            }
            let fp = if !used_first {
                used_first = true;
                first_prefix.clone()
            } else {
                cont_prefix.clone()
            };
            let wrapped = wrap_tagged_impl(
                combined,
                fp,
                cont_prefix.clone(),
                self.available_width,
                false,
                self.base_gutter(),
            );
            self.extend_wrapped(wrapped);
        }
    }

    fn finish(mut self) -> LinkedLines {
        self.flush_inline_line(false);
        // Trim any stray leading or trailing blank lines (shifting link segments with them).
        let is_blank = |l: &Line<'_>| l.spans.iter().all(|s| s.content.trim().is_empty());
        let leading = self.rows.lines.iter().take_while(|l| is_blank(l)).count();
        self.rows.drain_front(leading);
        while self.rows.last().is_some_and(is_blank) {
            self.rows.pop_back();
        }
        // A trimmed leading row may have been the first row of a wrapped logical line.
        if let Some(first) = self.rows.meta.first_mut()
            && first.join == RowJoin::Soft
        {
            first.join = RowJoin::Hard;
            first.sep = "".into();
        }
        let RowBuf { lines, meta, links } = self.rows;
        debug_assert_eq!(lines.len(), meta.len());
        LinkedLines {
            lines,
            links,
            targets: std::mem::take(&mut self.inline.targets),
            meta,
        }
    }
}

fn heading_style(level: HeadingLevel) -> Style {
    match level {
        HeadingLevel::H1 => Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        HeadingLevel::H2 => Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
        HeadingLevel::H3 => Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
        HeadingLevel::H4 | HeadingLevel::H5 | HeadingLevel::H6 => Style::default()
            .fg(Color::Gray)
            .add_modifier(Modifier::BOLD),
    }
}

/// Checks whether the raw Markdown `source` contains at least one blank line
/// strictly between the previous block (`prev_start..prev_end`) and the next
/// block (`next_start`).
///
/// Works cleanly even when `pulldown-cmark` includes trailing newlines or blank
/// lines inside `prev_end` (e.g. after a list or paragraph) by backing `a` up
/// over trailing blank lines before inspecting the gap up to `next_start`.
fn has_blank_line_between(
    source: &str,
    prev_start: usize,
    prev_end: usize,
    next_start: usize,
    in_blockquote: bool,
) -> bool {
    let min_pos = prev_start.min(source.len());
    let b = next_start.min(source.len());
    let mut a = prev_end.min(b);

    // Back `a` up over trailing whitespace and blank blockquote lines that
    // pulldown-cmark may have absorbed into `prev_end`.
    loop {
        let mut cursor = a;
        while cursor > min_pos {
            let Some(ch) = source[min_pos..cursor].chars().next_back() else {
                break;
            };
            if matches!(ch, ' ' | '\t' | '\r' | '\n') {
                cursor -= ch.len_utf8();
            } else {
                break;
            }
        }
        a = cursor;

        if !in_blockquote || a <= min_pos {
            break;
        }
        // Check if the line ending at `a` consists solely of whitespace and `>` markers.
        let line_start = source[min_pos..a]
            .rfind('\n')
            .map_or(min_pos, |rel| min_pos + rel + 1);
        let line = &source[line_start..a];
        if !line.is_empty() && line.chars().all(|c| matches!(c, ' ' | '\t' | '\r' | '>')) {
            a = line_start;
        } else {
            break;
        }
    }

    if a >= b {
        return false;
    }

    let gap = &source[a..b];
    let mut parts = gap.split('\n');
    // Skip remainder of the line containing `a`.
    let _first = parts.next();
    let middle_and_last: Vec<&str> = parts.collect();
    if middle_and_last.len() < 2 {
        return false;
    }
    // Check every complete line strictly between `a`'s line and `b`'s line.
    for mid in &middle_and_last[..middle_and_last.len() - 1] {
        let trimmed = mid.trim();
        if trimmed.is_empty() {
            return true;
        }
        if in_blockquote && trimmed.chars().all(|c| matches!(c, '>' | ' ' | '\t')) {
            return true;
        }
    }
    false
}

/// Truncates prefix spans on grapheme boundaries so their total display width
/// never exceeds `max_width`.
fn clamp_prefix_spans(spans: Vec<Span<'static>>, max_width: usize) -> Vec<Span<'static>> {
    if spans_width(&spans) <= max_width {
        return spans;
    }
    if max_width == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut used = 0usize;
    for span in spans {
        for g in span.styled_graphemes(Style::default()) {
            let gw = Span::raw(g.symbol).width();
            if used + gw > max_width {
                return out;
            }
            push_merged_span(&mut out, g.symbol, g.style);
            used += gw;
        }
    }
    out
}

/// Wraps a single logical line of styled spans onto one or more visual [`Line`]s
/// using grapheme-aware display widths (`Span::styled_graphemes` + `Span::width`),
/// prepending `first_prefix` on the first visual line and `cont_prefix` on
/// wrapped continuation lines, and dropping wrap-point whitespace cleanly.
/// The first `hard_gutter` cells of the first row are never copied.
fn wrap_styled_spans(
    spans: Vec<Span<'static>>,
    first_prefix: Vec<Span<'static>>,
    cont_prefix: Vec<Span<'static>>,
    available_width: usize,
    preserve_leading_indent: bool,
    hard_gutter: usize,
) -> WrappedRows {
    wrap_tagged_impl(
        spans.into_iter().map(TaggedSpan::plain).collect(),
        first_prefix,
        cont_prefix,
        available_width,
        preserve_leading_indent,
        hard_gutter,
    )
}

/// [`wrap_styled_spans`] for ticket-link-tagged spans: returns the wrapped rows plus one
/// [`LinkSeg`] (relative to the returned lines) per same-link run on each visual line.
pub(crate) fn wrap_tagged_spans(
    spans: Vec<TaggedSpan>,
    first_prefix: Vec<Span<'static>>,
    cont_prefix: Vec<Span<'static>>,
    available_width: usize,
    hard_gutter: usize,
) -> WrappedRows {
    wrap_tagged_impl(
        spans,
        first_prefix,
        cont_prefix,
        available_width,
        false,
        hard_gutter,
    )
}

/// Wraps tagged spans and records copy metadata: row 0 is `Hard` with
/// `gutter = min(hard_gutter, first prefix width)` and the wrapper's dropped leading
/// whitespace as `lead`; rows 1.. are `Soft` with `gutter = cont prefix width` and the exact
/// whitespace dropped at each break as `sep`.
pub(crate) fn wrap_tagged_impl(
    spans: Vec<TaggedSpan>,
    first_prefix: Vec<Span<'static>>,
    cont_prefix: Vec<Span<'static>>,
    available_width: usize,
    preserve_leading_indent: bool,
    hard_gutter: usize,
) -> WrappedRows {
    let width = available_width.max(1);
    let max_prefix = if width >= 5 {
        width - 4
    } else {
        width.saturating_sub(1)
    };
    let eff_first = clamp_prefix_spans(first_prefix, max_prefix);
    let eff_cont = clamp_prefix_spans(cont_prefix, max_prefix);
    let first_budget = width.saturating_sub(spans_width(&eff_first)).max(1);
    let cont_budget = width.saturating_sub(spans_width(&eff_cont)).max(1);

    let wrapped_rows =
        wrap_styled_spans_inner(spans, first_budget, cont_budget, preserve_leading_indent);

    let first_w = spans_width(&eff_first);
    let cont_w = spans_width(&eff_cont);
    let to_u16 = |w: usize| w.min(u16::MAX as usize) as u16;
    let hard_meta = |lead: &str| RowMeta {
        lead: lead.into(),
        ..RowMeta::hard(to_u16(hard_gutter.min(first_w)))
    };

    if wrapped_rows.is_empty() {
        return WrappedRows {
            lines: vec![Line::from(eff_first)],
            meta: vec![hard_meta("")],
            segs: Vec::new(),
        };
    }

    let mut out = WrappedRows::default();
    for (idx, row) in wrapped_rows.into_iter().enumerate() {
        let (mut line_spans, prefix_w) = if idx == 0 {
            (eff_first.clone(), first_w)
        } else {
            (eff_cont.clone(), cont_w)
        };
        push_row_link_segs(&row.spans, prefix_w, idx, &mut out.segs);
        for t in row.spans {
            push_merged_span(&mut line_spans, t.span.content.as_ref(), t.span.style);
        }
        out.lines.push(Line::from(line_spans));
        out.meta.push(if idx == 0 {
            hard_meta(&row.lead)
        } else {
            RowMeta::soft(to_u16(cont_w), &row.sep)
        });
    }
    out
}

/// One wrapped row: its spans plus the exact source graphemes the wrapper did not render
/// in front of it (`lead` on row 0, `sep` at a break).
#[derive(Debug, Clone, Default)]
struct WrappedRow {
    spans: Vec<TaggedSpan>,
    lead: String,
    sep: String,
}

/// Core grapheme-aware word wrapper producing rows of styled spans bounded by
/// `first_budget` (row 0) and `cont_budget` (rows 1..), recording every whitespace grapheme
/// it drops so copying can restore the source byte-exact.
fn wrap_styled_spans_inner(
    spans: Vec<TaggedSpan>,
    first_budget: usize,
    cont_budget: usize,
    preserve_leading_indent: bool,
) -> Vec<WrappedRow> {
    struct OwnedGrapheme {
        symbol: String,
        style: Style,
        link: Option<usize>,
        width: usize,
        is_ws: bool,
    }

    let mut graphemes: Vec<OwnedGrapheme> = Vec::new();
    for t in &spans {
        for g in t.span.styled_graphemes(Style::default()) {
            let w = Span::raw(g.symbol).width();
            let is_ws = !g.symbol.is_empty() && g.symbol.chars().all(char::is_whitespace);
            graphemes.push(OwnedGrapheme {
                symbol: g.symbol.to_string(),
                style: g.style,
                link: t.link,
                width: w,
                is_ws,
            });
        }
    }

    if graphemes.is_empty() {
        return Vec::new();
    }

    let mut rows: Vec<WrappedRow> = Vec::new();
    let mut cur_spans: Vec<TaggedSpan> = Vec::new();
    // `lead` of row 0 or `sep` of a continuation row, for the row being built.
    let mut cur_extra = String::new();
    let mut cur_w = 0usize;
    let mut pending_ws: Vec<(String, Style, Option<usize>, usize)> = Vec::new();
    let mut pending_ws_w = 0usize;
    let mut is_first = true;
    let mut seen_non_ws = false;

    let budget_for = |first: bool| -> usize {
        if first {
            first_budget.max(1)
        } else {
            cont_budget.max(1)
        }
    };
    let flush = |rows: &mut Vec<WrappedRow>,
                 spans: &mut Vec<TaggedSpan>,
                 extra: &mut String,
                 first: bool| {
        let extra = std::mem::take(extra);
        let (lead, sep) = if first {
            (extra, String::new())
        } else {
            (String::new(), extra)
        };
        rows.push(WrappedRow {
            spans: std::mem::take(spans),
            lead,
            sep,
        });
    };

    let mut i = 0usize;
    while i < graphemes.len() {
        if graphemes[i].is_ws {
            let start = i;
            while i < graphemes.len() && graphemes[i].is_ws {
                i += 1;
            }
            if !seen_non_ws && preserve_leading_indent && is_first {
                // Preserve code-block leading indentation on line 0. When it is wider than the
                // budget, render its last `limit` cells and keep the excess as `lead`.
                let limit = budget_for(true);
                let mut keep_from = i;
                let mut kept_w = 0usize;
                while keep_from > start && cur_w + kept_w + graphemes[keep_from - 1].width <= limit
                {
                    keep_from -= 1;
                    kept_w += graphemes[keep_from].width;
                }
                for g in &graphemes[start..keep_from] {
                    cur_extra.push_str(&g.symbol);
                }
                for g in &graphemes[keep_from..i] {
                    push_merged_tagged(&mut cur_spans, &g.symbol, g.style, g.link);
                    cur_w += g.width;
                }
            } else if cur_w > 0 {
                // Defer whitespace until we know the next word fits on the same line.
                for g in &graphemes[start..i] {
                    pending_ws.push((g.symbol.clone(), g.style, g.link, g.width));
                    pending_ws_w += g.width;
                }
            } else {
                // At the start of a line (cur_w == 0): leading wrap whitespace is dropped and
                // recorded.
                for g in &graphemes[start..i] {
                    cur_extra.push_str(&g.symbol);
                }
            }
        } else {
            seen_non_ws = true;
            let start = i;
            let mut word_w = 0usize;
            while i < graphemes.len() && !graphemes[i].is_ws {
                word_w += graphemes[i].width;
                i += 1;
            }

            let limit = budget_for(is_first);
            if cur_w > 0 && cur_w + pending_ws_w + word_w <= limit {
                for (sym, st, link, w) in pending_ws.drain(..) {
                    push_merged_tagged(&mut cur_spans, &sym, st, link);
                    cur_w += w;
                }
                pending_ws_w = 0;
                for g in &graphemes[start..i] {
                    push_merged_tagged(&mut cur_spans, &g.symbol, g.style, g.link);
                    cur_w += g.width;
                }
                continue;
            }

            if cur_w == 0 && word_w <= limit {
                for (sym, ..) in pending_ws.drain(..) {
                    cur_extra.push_str(&sym);
                }
                pending_ws_w = 0;
                for g in &graphemes[start..i] {
                    push_merged_tagged(&mut cur_spans, &g.symbol, g.style, g.link);
                    cur_w += g.width;
                }
                continue;
            }

            // Word does not fit on the current line.
            if cur_w > 0 {
                // Flush current line; `pending_ws` (dropped at the break) becomes the next
                // row's `sep`.
                flush(&mut rows, &mut cur_spans, &mut cur_extra, is_first);
                cur_w = 0;
                for (sym, ..) in pending_ws.drain(..) {
                    cur_extra.push_str(&sym);
                }
                pending_ws_w = 0;
                is_first = false;

                let next_limit = budget_for(false);
                if word_w <= next_limit {
                    for g in &graphemes[start..i] {
                        push_merged_tagged(&mut cur_spans, &g.symbol, g.style, g.link);
                        cur_w += g.width;
                    }
                    continue;
                }
            }

            // Single word wider than an entire line: split cleanly on grapheme boundaries
            // (a mid-word split drops nothing, so its `sep` is empty).
            for (sym, ..) in pending_ws.drain(..) {
                cur_extra.push_str(&sym);
            }
            pending_ws_w = 0;
            for g in &graphemes[start..i] {
                let lim = budget_for(is_first);
                if cur_w > 0 && cur_w + g.width > lim {
                    flush(&mut rows, &mut cur_spans, &mut cur_extra, is_first);
                    cur_w = 0;
                    is_first = false;
                }
                push_merged_tagged(&mut cur_spans, &g.symbol, g.style, g.link);
                cur_w += g.width;
            }
        }
    }

    // Trailing whitespace at the end of the input is dropped (copy trims it anyway).
    if !cur_spans.is_empty() {
        flush(&mut rows, &mut cur_spans, &mut cur_extra, is_first);
    }

    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::queries::parse_mentions;

    fn spans_text(spans: &[Span<'_>]) -> String {
        spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn line_text(line: &Line<'_>) -> String {
        spans_text(&line.spans)
    }

    fn lines_text(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(line_text).collect()
    }

    #[test]
    fn headings_strip_hashes_apply_semantic_bold_colors_and_no_extra_blank_lines() {
        let md =
            "# H1 Title\n## H2 Section\n### H3 Sub\n#### H4 Minor\n##### H5 Tiny\n###### H6 Micro";
        let lines = render_markdown_lines(md, "  ", 80, MarkdownOptions::default());
        let texts = lines_text(&lines);
        assert_eq!(
            texts,
            vec![
                "  H1 Title",
                "  H2 Section",
                "  H3 Sub",
                "  H4 Minor",
                "  H5 Tiny",
                "  H6 Micro",
            ]
        );
        // Check semantic styles
        let h1 = lines[0]
            .spans
            .iter()
            .find(|s| s.content == "H1 Title")
            .unwrap();
        assert_eq!(h1.style.fg, Some(Color::Cyan));
        assert!(h1.style.add_modifier.contains(Modifier::BOLD));
        assert!(h1.style.add_modifier.contains(Modifier::UNDERLINED));

        let h2 = lines[1]
            .spans
            .iter()
            .find(|s| s.content == "H2 Section")
            .unwrap();
        assert_eq!(h2.style.fg, Some(Color::Cyan));
        assert!(h2.style.add_modifier.contains(Modifier::BOLD));

        let h3 = lines[2]
            .spans
            .iter()
            .find(|s| s.content == "H3 Sub")
            .unwrap();
        assert_eq!(h3.style.fg, Some(Color::White));
        assert!(h3.style.add_modifier.contains(Modifier::BOLD));

        let h4 = lines[3]
            .spans
            .iter()
            .find(|s| s.content == "H4 Minor")
            .unwrap();
        assert_eq!(h4.style.fg, Some(Color::Gray));
        assert!(h4.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn source_driven_blank_line_separators_never_invent_blank_rows_or_break_after_headings() {
        // 1. List interrupting paragraph without blank line: no invented blank line.
        let compact_list = render_markdown_lines(
            "**Summary:**\n- a\n- b",
            "  ",
            80,
            MarkdownOptions::default(),
        );
        assert_eq!(
            lines_text(&compact_list),
            vec!["  Summary:", "  • a", "  • b"]
        );

        // 2. Heading followed immediately by body (and even with blank line): never adds separator after heading.
        let tight_heading =
            render_markdown_lines("## Heading\nbody", "  ", 80, MarkdownOptions::default());
        assert_eq!(lines_text(&tight_heading), vec!["  Heading", "  body"]);

        let loose_heading =
            render_markdown_lines("## Heading\n\nbody", "  ", 80, MarkdownOptions::default());
        assert_eq!(lines_text(&loose_heading), vec!["  Heading", "  body"]);

        // 3. Explicit blank line between paragraphs / before heading preserves 1 separator.
        let separated = render_markdown_lines(
            "First para\n\nSecond para\n\n\n## Next\n\nUnder heading",
            "  ",
            80,
            MarkdownOptions::default(),
        );
        assert_eq!(
            lines_text(&separated),
            vec![
                "  First para",
                "",
                "  Second para",
                "",
                "  Next",
                "  Under heading",
            ]
        );
    }

    #[test]
    fn raw_html_inline_and_block_render_as_literal_text() {
        // InlineHtml placeholder `<slug>` must retain every character.
        let inline_cmd = r#"run ab msg post build-<slug> "x""#;
        let lines = render_markdown_lines(inline_cmd, "  ", 80, MarkdownOptions::default());
        assert_eq!(lines_text(&lines), vec![format!("  {inline_cmd}")]);

        let inline_spans = render_inline_markdown(inline_cmd, MarkdownOptions::default());
        assert_eq!(spans_text(&inline_spans), inline_cmd);

        // HtmlBlock (`<details>`) retains every character without dropping or dimming.
        let html_block = "<details>\n<summary>Build logs for <slug></summary>\nline 1\n</details>";
        let lines = render_markdown_lines(html_block, "  ", 80, MarkdownOptions::default());
        assert_eq!(
            lines_text(&lines),
            vec![
                "  <details>",
                "  <summary>Build logs for <slug></summary>",
                "  line 1",
                "  </details>",
            ]
        );
        for line in &lines {
            for s in &line.spans {
                assert_ne!(
                    s.style.fg,
                    Some(Color::DarkGray),
                    "HTML block must not be dimmed: {line:?}"
                );
            }
        }
    }

    #[test]
    fn inline_styles_nesting_and_code_precedence() {
        let opts = MarkdownOptions {
            base_style: Style::default().fg(Color::Gray),
            allowed_mentions: None,
            ..Default::default()
        };
        let spans = render_inline_markdown(
            "**bold** *italic* ~~strike~~ ***both*** `code` **bold `code` @user**",
            opts,
        );
        assert_eq!(
            spans_text(&spans),
            "bold italic strike both code bold code @user"
        );

        let bold = spans.iter().find(|s| s.content == "bold").unwrap();
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(bold.style.fg, Some(Color::White));

        let italic = spans.iter().find(|s| s.content == "italic").unwrap();
        assert!(italic.style.add_modifier.contains(Modifier::ITALIC));

        let strike = spans.iter().find(|s| s.content == "strike").unwrap();
        assert!(strike.style.add_modifier.contains(Modifier::CROSSED_OUT));

        let both = spans.iter().find(|s| s.content == "both").unwrap();
        assert!(both.style.add_modifier.contains(Modifier::BOLD));
        assert!(both.style.add_modifier.contains(Modifier::ITALIC));

        let code = spans.iter().find(|s| s.content == "code").unwrap();
        assert_eq!(code.style.fg, Some(Color::Yellow));

        // Code inside bold inherits BOLD.
        let bold_code = spans.iter().filter(|s| s.content == "code").nth(1).unwrap();
        assert_eq!(bold_code.style.fg, Some(Color::Yellow));
        assert!(bold_code.style.add_modifier.contains(Modifier::BOLD));

        // Inline code suppresses bold and mentions.
        let suppressed = render_inline_markdown(
            "Run `**not bold** @director` and ``a `b` c``",
            MarkdownOptions::default(),
        );
        assert_eq!(
            spans_text(&suppressed),
            "Run **not bold** @director and a `b` c"
        );
        assert!(!suppressed.iter().any(|s| s.style.fg == Some(Color::Cyan)));
    }

    #[test]
    fn mentions_match_board_routing_across_style_boundaries_and_fragmentation() {
        // 1. Non-routed across style boundaries (`**@lead**`, `foo**@user**`) must NOT highlight
        //    even when `lead` / `user` IS routed elsewhere or `allowed_mentions` is None.
        let body = "**@lead** and foo**@user** and foo_@user alongside @lead and @user";
        let routed = parse_mentions(body);
        assert_eq!(routed, vec!["lead", "user"]);

        for allowed in [None, Some(routed.as_slice())] {
            let opts = MarkdownOptions {
                base_style: Style::default(),
                allowed_mentions: allowed,
                ..Default::default()
            };
            let lines = render_markdown_lines(body, "", 120, opts);
            let cyan_tokens: Vec<&str> = lines[0]
                .spans
                .iter()
                .filter(|s| s.style.fg == Some(Color::Cyan))
                .map(|s| s.content.as_ref())
                .collect();
            assert_eq!(
                cyan_tokens,
                vec!["@lead", "@user"],
                "only the two genuinely routed mentions should highlight (allowed={allowed:?}): {:?}",
                lines[0].spans
            );
            // Verify the first `@lead` (from `**@lead**`) is bold, NOT cyan.
            assert_eq!(lines[0].spans[0].content, "@lead");
            assert!(
                lines[0].spans[0]
                    .style
                    .add_modifier
                    .contains(Modifier::BOLD)
            );
            assert_ne!(lines[0].spans[0].style.fg, Some(Color::Cyan));
        }

        // 2. Underscore handles (`@foo_bar`) coalesce cleanly and highlight; `foo_@user` does not.
        let underscore = render_inline_markdown(
            "Ping @foo_bar and (@user), @director: not foo_@user or @bad/slug or @lead's or @lead—see or a@b.com",
            MarkdownOptions::default(),
        );
        let cyan: Vec<&str> = underscore
            .iter()
            .filter(|s| s.style.fg == Some(Color::Cyan))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(cyan, vec!["@foo_bar", "@user", "@director"]);

        // 3. `allowed_mentions` gates highlights.
        let gated = render_inline_markdown(
            "@director and @lead",
            MarkdownOptions {
                base_style: Style::default(),
                allowed_mentions: Some(&["director".to_string()]),
                ..Default::default()
            },
        );
        let cyan_gated: Vec<&str> = gated
            .iter()
            .filter(|s| s.style.fg == Some(Color::Cyan))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(cyan_gated, vec!["@director"]);
    }

    #[test]
    fn links_autolinks_and_images_render_without_duplicate_urls() {
        let spans = render_inline_markdown(
            "[Autobuild](https://example.com) and [https://same.io](https://same.io) and <https://auto.io> and <a@b.com> and [](https://empty.io) and ![diagram](https://img.io/a.png)",
            MarkdownOptions::default(),
        );
        let text = spans_text(&spans);
        assert_eq!(
            text,
            "Autobuild (https://example.com) and https://same.io and https://auto.io and a@b.com and https://empty.io and [image: diagram] (https://img.io/a.png)"
        );

        let label = spans.iter().find(|s| s.content == "Autobuild").unwrap();
        assert_eq!(label.style.fg, Some(Color::Cyan));
        assert!(label.style.add_modifier.contains(Modifier::UNDERLINED));

        let url = spans
            .iter()
            .find(|s| s.content == " (https://example.com)")
            .unwrap();
        assert_eq!(url.style.fg, Some(Color::DarkGray));

        // Mentions inside link labels are NOT highlighted as mentions (stay link style).
        let link_mention = render_inline_markdown(
            "[@director](https://example.com)",
            MarkdownOptions::default(),
        );
        let lm = link_mention
            .iter()
            .find(|s| s.content == "@director")
            .unwrap();
        assert!(lm.style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn lists_nested_hanging_indent_and_tight_and_loose_tasklists() {
        let md = "\
- Top item
  - Nested A
    - Deep item
- Second

5. Five
6. Six

- [x] Done tight
- [ ] Todo tight

- [x] Done loose

- [ ] Todo loose";
        let lines = render_markdown_lines(md, "  ", 80, MarkdownOptions::default());
        let texts = lines_text(&lines);
        assert_eq!(
            texts,
            vec![
                "  • Top item",
                "    • Nested A",
                "      • Deep item",
                "  • Second",
                "",
                "  5. Five",
                "  6. Six",
                "",
                "  [x] Done tight",
                "  [ ] Todo tight",
                "",
                "  [x] Done loose",
                "",
                "  [ ] Todo loose",
            ]
        );
        // Never duplicate `• [x]`.
        assert!(!texts.iter().any(|t| t.contains("• [")));

        // Checked task marker is Green + BOLD.
        let checked_line = lines
            .iter()
            .find(|l| line_text(l).contains("[x] Done tight"))
            .unwrap();
        let chk = checked_line
            .spans
            .iter()
            .find(|s| s.content == "[x] ")
            .unwrap();
        assert_eq!(chk.style.fg, Some(Color::Green));
        assert!(chk.style.add_modifier.contains(Modifier::BOLD));

        // Hanging indent on wrapped list item and tasklist item.
        let wrapped = render_markdown_lines(
            "- [x] alpha beta gamma delta epsilon",
            "  ",
            22,
            MarkdownOptions::default(),
        );
        let wtexts = lines_text(&wrapped);
        assert!(wtexts.len() >= 2, "expected wrapping: {wtexts:?}");
        assert!(wtexts[0].starts_with("  [x] "));
        assert!(wtexts[1].starts_with("      "));
        for l in &wrapped {
            assert!(
                l.width() <= 22,
                "overflowed width: {:?} ({})",
                line_text(l),
                l.width()
            );
            assert!(
                !line_text(l).ends_with(' '),
                "trailing whitespace at wrap point: {:?}",
                line_text(l)
            );
        }
    }

    #[test]
    fn blockquotes_nested_and_with_code_block() {
        let md =
            "> Outer **bold** quote\n>\n> > Nested quote\n>\n> ```rust\n> let x = @lead;\n> ```";
        let lines = render_markdown_lines(md, "  ", 60, MarkdownOptions::default());
        let texts = lines_text(&lines);
        assert_eq!(
            texts,
            vec![
                "  ▎ Outer bold quote",
                "  ▎",
                "  ▎ ▎ Nested quote",
                "  ▎",
                "  ▎ │ rust",
                "  ▎ │ let x = @lead;",
            ]
        );
        let bold = lines[0].spans.iter().find(|s| s.content == "bold").unwrap();
        assert_eq!(bold.style.fg, Some(Color::White));
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        assert!(bold.style.add_modifier.contains(Modifier::ITALIC));

        // Code inside blockquote suppresses `@lead` cyan highlight.
        let code_line = lines.last().unwrap();
        assert!(
            code_line
                .spans
                .iter()
                .any(|s| s.content.contains("@lead") && s.style.fg == Some(Color::Yellow))
        );
        assert!(
            !code_line
                .spans
                .iter()
                .any(|s| s.content.contains("@lead") && s.style.fg == Some(Color::Cyan))
        );
    }

    #[test]
    fn code_blocks_fenced_tilde_indented_sanitized_and_unclosed_safe() {
        let md = "```rust\n\tlet s = \"\x1b[31m@director **x**\x1b[0m\";\n```\n\n~~~py\nprint(1)\n~~~\n\n    indented_code()";
        let lines = render_markdown_lines(md, "  ", 80, MarkdownOptions::default());
        let texts = lines_text(&lines);
        assert_eq!(
            texts,
            vec![
                "  │ rust",
                "  │     let s = \"@director **x**\";",
                "",
                "  │ py",
                "  │ print(1)",
                "",
                "  │ indented_code()",
            ]
        );
        for l in &lines {
            let t = line_text(l);
            assert!(!t.contains('\x1b'));
            assert!(!t.contains('\t'));
        }

        // Entity-encoded control chars (`&#x1b;[31m`, `&#x9b;`) decode and are stripped.
        let entity_ctrl = render_inline_markdown(
            "safe &#x1b;[31mred&#x1b;[0m and &#x9b;end",
            MarkdownOptions::default(),
        );
        let etext = spans_text(&entity_ctrl);
        assert!(!etext.contains('\x1b'));
        assert!(!etext.contains('\u{9b}'));
        assert!(!etext.contains("[31m"), "CSI params leaked: {etext:?}");
        assert_eq!(etext, "safe red and end");

        // Unclosed fence renders safely.
        let unclosed =
            render_markdown_lines("```sh\necho @user", "  ", 60, MarkdownOptions::default());
        assert_eq!(lines_text(&unclosed), vec!["  │ sh", "  │ echo @user"]);
    }

    #[test]
    fn horizontal_rules_fit_strictly_within_available_width() {
        for width in [12, 30, 80] {
            let lines = render_markdown_lines("---", "      ", width, MarkdownOptions::default());
            assert_eq!(lines.len(), 1);
            assert!(
                lines[0].width() <= width,
                "rule width {} > {width}",
                lines[0].width()
            );
            assert!(line_text(&lines[0]).contains('─'));
        }
    }

    #[test]
    fn gfm_tables_wide_narrow_aligned_ragged_and_utf8_never_overflow() {
        let md = "\
| Col | Align | Notes |
|---|:---:|---:|
| **A** | `ok` | 100 |
| 日本語 | middle value here | 42 |
| Ragged |";

        // Wide viewport: clean wide separators ` │ ` and `─┼─`.
        let wide = render_markdown_lines(md, "  ", 100, MarkdownOptions::default());
        assert!(wide.len() >= 5);
        assert!(line_text(&wide[1]).contains("─┼─"));
        for l in &wide {
            assert!(l.width() <= 100, "wide table overflow: {:?}", line_text(l));
        }
        // Header cells are bold.
        assert!(
            wide[0]
                .spans
                .iter()
                .any(|s| s.content == "Col" && s.style.add_modifier.contains(Modifier::BOLD))
        );

        // Narrow viewport (36 cols and 24 cols): wraps/shrinks cleanly without overflowing.
        for width in [36, 24, 14] {
            let narrow = render_markdown_lines(md, "  ", width, MarkdownOptions::default());
            assert!(!narrow.is_empty());
            for l in &narrow {
                assert!(
                    l.width() <= width,
                    "table line overflowed {width} cols (width={}): {:?}",
                    l.width(),
                    line_text(l)
                );
            }
        }
    }

    #[test]
    fn grapheme_wrapping_keeps_zwj_emoji_intact_and_drops_wrap_whitespace() {
        let md = "hello 👨‍👩‍👧‍👦 world ⚠️🚀 test";
        let lines = render_markdown_lines(md, "  ", 14, MarkdownOptions::default());
        let joined: String = lines_text(&lines).join("\n");
        assert!(
            joined.contains("👨‍👩‍👧‍👦"),
            "ZWJ emoji was split or corrupted:\n{joined}"
        );
        for l in &lines {
            let t = line_text(l);
            assert!(
                l.width() <= 14,
                "line overflowed 14: {t:?} (w={})",
                l.width()
            );
            assert!(!t.ends_with(' '), "trailing space at wrap break: {t:?}");
            assert!(
                !t.strip_prefix("  ").unwrap_or(&t).starts_with(' '),
                "leading space after indent on wrapped line: {t:?}"
            );
        }
    }

    #[test]
    fn tiny_viewports_deep_nesting_empty_and_pathological_inputs() {
        // Empty / whitespace-only inputs produce empty Vec without panicking.
        assert!(render_markdown_lines("", "  ", 80, MarkdownOptions::default()).is_empty());
        assert!(
            render_markdown_lines("   \n\n  ", "  ", 80, MarkdownOptions::default()).is_empty()
        );
        assert!(render_inline_markdown("", MarkdownOptions::default()).is_empty());
        assert_eq!(
            spans_text(&render_inline_markdown("   ", MarkdownOptions::default())),
            "   "
        );

        // Deeply nested quotes & lists at tiny widths never panic or infinite-loop.
        let deep = "> > > > > - - - - - superlongwordwithoutspaces";
        for w in [8, 12] {
            let lines = render_markdown_lines(deep, "  ", w, MarkdownOptions::default());
            assert!(!lines.is_empty());
            for l in &lines {
                assert!(
                    l.width() <= w,
                    "deep nesting overflowed {w}: {:?}",
                    line_text(l)
                );
            }
        }

        // Linear-time check on pathological inputs.
        let pathological_bold = "** ".repeat(5000);
        let pathological_unmatched_code: String =
            (1..=80).map(|n| format!("{} ", "`".repeat(n))).collect();
        let pathological_unclosed = "**word ".repeat(3000);
        let started = std::time::Instant::now();
        let _ = render_inline_markdown(&pathological_bold, MarkdownOptions::default());
        let _ = render_inline_markdown(&pathological_unmatched_code, MarkdownOptions::default());
        let _ = render_inline_markdown(&pathological_unclosed, MarkdownOptions::default());
        assert!(
            started.elapsed().as_secs() < 2,
            "pathological markdown parsing took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn render_inline_markdown_sentinel_prevents_block_hijacking() {
        for input in [
            "# not a heading",
            "- not a bullet",
            "1. not an ordered list",
            "> not a quote",
            "---",
            "    not indented code",
        ] {
            let spans = render_inline_markdown(input, MarkdownOptions::default());
            assert_eq!(
                spans_text(&spans),
                input,
                "block syntax hijacked inline input `{input}`"
            );
        }
    }

    // --- T-83: internal ticket links `[label](ticket:<id>)` ----------------------------------

    fn linked(md: &str, indent: &str, width: usize) -> LinkedLines {
        render_markdown_linked(md, indent, width, MarkdownOptions::default())
    }

    /// The text of the `seg.width` display cells starting at column `seg.col` of its line.
    fn seg_text(lines: &[Line<'_>], seg: &LinkSeg) -> String {
        let mut out = String::new();
        let mut col = 0usize;
        for span in &lines[seg.line].spans {
            for g in span.styled_graphemes(Style::default()) {
                let w = Span::raw(g.symbol).width();
                if col >= seg.col && col + w <= seg.col + seg.width {
                    out.push_str(g.symbol);
                }
                col += w;
            }
        }
        out
    }

    /// The style of the cell at display column `col` of `line`.
    fn style_at(line: &Line<'_>, col: usize) -> Option<Style> {
        let mut x = 0usize;
        for span in &line.spans {
            for g in span.styled_graphemes(Style::default()) {
                let w = Span::raw(g.symbol).width();
                if col >= x && col < x + w {
                    return Some(g.style);
                }
                x += w;
            }
        }
        None
    }

    fn assert_segs_match(out: &LinkedLines, expected: &[(&str, &str)]) {
        let got: Vec<(String, String)> = out
            .links
            .iter()
            .map(|seg| (seg_text(&out.lines, seg), out.targets[seg.link].clone()))
            .collect();
        let want: Vec<(String, String)> = expected
            .iter()
            .map(|(t, id)| (t.to_string(), id.to_string()))
            .collect();
        assert_eq!(got, want, "lines: {:?}", lines_text(&out.lines));
    }

    #[test]
    fn ticket_links_render_label_only_and_record_targets() {
        let out = linked(
            "See [T-42](ticket:T-42), [#42](ticket:#42) and [ENG-123](ticket:ENG-123).",
            "",
            80,
        );
        assert_eq!(lines_text(&out.lines), vec!["See T-42, #42 and ENG-123."]);
        assert!(!lines_text(&out.lines).concat().contains("(ticket:"));
        assert_eq!(out.targets, vec!["T-42", "#42", "ENG-123"]);
        assert_segs_match(
            &out,
            &[("T-42", "T-42"), ("#42", "#42"), ("ENG-123", "ENG-123")],
        );

        let style = style_at(&out.lines[0], out.links[0].col).unwrap();
        assert_eq!(style.fg, Some(Color::Cyan));
        assert!(style.add_modifier.contains(Modifier::UNDERLINED));

        // Scheme is ASCII case-insensitive; a label with a title keeps the whole label.
        let upper = linked("[T-42: Fix login](TICKET:T-42)", "", 80);
        assert_eq!(lines_text(&upper.lines), vec!["T-42: Fix login"]);
        assert_segs_match(&upper, &[("T-42: Fix login", "T-42")]);

        // External links keep their ` (url)` suffix and are never ticket links.
        let ext = linked("[spec](https://example.com)", "", 80);
        assert_eq!(lines_text(&ext.lines), vec!["spec (https://example.com)"]);
        assert!(ext.links.is_empty() && ext.targets.is_empty());
    }

    #[test]
    fn ticket_link_empty_label_falls_back_to_id_and_empty_id_is_plain_text() {
        let out = linked("x [](ticket:T-9) y", "", 80);
        assert_eq!(lines_text(&out.lines), vec!["x T-9 y"]);
        assert_segs_match(&out, &[("T-9", "T-9")]);

        for md in ["[x](ticket:)", "[x](<ticket:   >)", "[x](<ticket:\u{7}  >)"] {
            let out = linked(md, "", 80);
            assert_eq!(lines_text(&out.lines), vec!["x"], "{md:?}");
            assert!(out.links.is_empty() && out.targets.is_empty(), "{md:?}");
            let style = style_at(&out.lines[0], 0).unwrap();
            assert!(
                !style.add_modifier.contains(Modifier::UNDERLINED) && style.fg != Some(Color::Cyan),
                "{md:?}: {style:?}"
            );
        }

        // The id is taken literally (no percent-decoding).
        let pct = linked("[x](ticket:%20)", "", 80);
        assert_eq!(pct.targets, vec!["%20"]);
        assert_segs_match(&pct, &[("x", "%20")]);

        assert_eq!(ticket_link_target("ticket: T-1 "), Some("T-1".to_string()));
        assert_eq!(ticket_link_target("Ticket:t-1"), Some("t-1".to_string()));
        assert_eq!(ticket_link_target("ticket:"), None);
        assert_eq!(ticket_link_target("https://x/ticket:T-1"), None);
        assert_eq!(ticket_link_target("tick"), None);
    }

    #[test]
    fn ticket_links_keep_enclosing_emphasis_modifiers() {
        let out = linked(
            "**[bold](ticket:T-1)** *[ital](ticket:T-2)* ~~[gone](ticket:T-3)~~",
            "",
            80,
        );
        assert_segs_match(&out, &[("bold", "T-1"), ("ital", "T-2"), ("gone", "T-3")]);
        let mods = [Modifier::BOLD, Modifier::ITALIC, Modifier::CROSSED_OUT];
        for (seg, m) in out.links.iter().zip(mods) {
            let style = style_at(&out.lines[seg.line], seg.col).unwrap();
            assert_eq!(style.fg, Some(Color::Cyan));
            assert!(
                style.add_modifier.contains(Modifier::UNDERLINED | m),
                "{style:?}"
            );
        }

        // A label with mixed styles is still one segment.
        let mixed = linked("[fix **login** now](ticket:T-5)", "", 80);
        assert_segs_match(&mixed, &[("fix login now", "T-5")]);
    }

    #[test]
    fn code_spans_fences_and_escapes_never_become_ticket_links() {
        for md in [
            "`[T-42](ticket:T-42)`",
            "```\n[T-42](ticket:T-42)\n```",
            "    [T-42](ticket:T-42)",
            "\\[T-42\\](ticket:T-42)",
            "[T-42]\\(ticket:T-42)",
            "<div>\n[T-42](ticket:T-42)\n</div>",
        ] {
            let out = linked(md, "", 80);
            assert!(out.links.is_empty() && out.targets.is_empty(), "{md:?}");
            assert!(
                lines_text(&out.lines).concat().contains("(ticket:T-42)"),
                "{md:?}: {:?}",
                lines_text(&out.lines)
            );
        }
    }

    #[test]
    fn wrapped_ticket_link_emits_one_segment_per_visual_row() {
        let out = linked(
            "Please review [the very long ticket label here](ticket:T-42) today",
            "  ",
            20,
        );
        assert!(out.lines.iter().all(|l| l.width() <= 20));
        assert!(out.links.len() >= 2, "{:?}", lines_text(&out.lines));
        assert!(out.links.iter().all(|s| s.link == 0));
        let joined: Vec<String> = out.links.iter().map(|s| seg_text(&out.lines, s)).collect();
        assert_eq!(joined.join(" "), "the very long ticket label here");
        // Continuation rows start at the hanging indent.
        assert!(out.links[1..].iter().all(|s| s.col == 2), "{:?}", out.links);
        // Rows are distinct and ascending.
        assert!(out.links.windows(2).all(|w| w[0].line < w[1].line));

        // An over-wide single word splits on grapheme boundaries across rows.
        let long = linked("[ABCDEFGHIJKLMNOPQRSTUVWXYZ](ticket:T-1)", "", 10);
        let parts: Vec<String> = long
            .links
            .iter()
            .map(|s| seg_text(&long.lines, s))
            .collect();
        assert_eq!(parts.concat(), "ABCDEFGHIJKLMNOPQRSTUVWXYZ");
        assert_eq!(long.links.len(), 3);

        // Wide graphemes keep exact display columns.
        let wide = linked("ab [修正バグ](ticket:T-42) 🚀 [x](ticket:T-7)", "", 80);
        assert_segs_match(&wide, &[("修正バグ", "T-42"), ("x", "T-7")]);
        assert_eq!(wide.links[0].col, 3);
        assert_eq!(wide.links[0].width, 8);

        // Tiny widths never produce out-of-bounds segments.
        for width in 1..=4 {
            let tiny = linked("> - [abc def](ticket:T-1)", "  ", width);
            for seg in &tiny.links {
                let line_w = tiny.lines[seg.line].width();
                assert!(seg.col + seg.width <= line_w.max(width), "{width}: {seg:?}");
            }
        }
    }

    #[test]
    fn ticket_link_segments_track_lists_blockquotes_and_headings() {
        let md = "## Head [H](ticket:T-1)\n\n- item [L](ticket:T-2)\n  1. nested [N](ticket:T-3)\n\n> quote [Q](ticket:T-4)\n> > deep [D](ticket:T-5)";
        let out = linked(md, "  ", 80);
        assert_segs_match(
            &out,
            &[
                ("H", "T-1"),
                ("L", "T-2"),
                ("N", "T-3"),
                ("Q", "T-4"),
                ("D", "T-5"),
            ],
        );
        // Duplicate ids are distinct links.
        let dup = linked("[a](ticket:T-1) [b](ticket:T-1)", "", 80);
        assert_eq!(dup.targets, vec!["T-1", "T-1"]);
        assert_eq!(
            dup.links.iter().map(|s| s.link).collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    #[test]
    fn ticket_link_segments_track_table_alignment_and_narrow_fallback() {
        let md = "| Left | Right | Center |\n|:-----|------:|:------:|\n| [a](ticket:T-1) | [b](ticket:T-2) | [c](ticket:T-3) |\n| wide cell text | x | middle text |";
        let out = linked(md, "", 80);
        assert_segs_match(&out, &[("a", "T-1"), ("b", "T-2"), ("c", "T-3")]);
        let row = line_text(&out.lines[out.links[0].line]);
        // Right-aligned `b` sits at the end of its column; centered `c` mid-column.
        assert!(
            row.contains("a              │     b │      c     "),
            "{row:?}"
        );

        // Header cells keep their tags (and gain bold).
        let head = linked("| [h](ticket:T-9) |\n|---|\n| x |", "", 80);
        assert_segs_match(&head, &[("h", "T-9")]);
        let style = style_at(&head.lines[0], head.links[0].col).unwrap();
        assert!(
            style
                .add_modifier
                .contains(Modifier::BOLD | Modifier::UNDERLINED)
        );

        // Ultra-narrow fallback (pipe-joined rows) still tracks columns.
        let narrow = linked(
            "| a | b | c | d |\n|---|---|---|---|\n| [x](ticket:T-1) | y | [z](ticket:T-2) | w |",
            "",
            6,
        );
        assert_segs_match(&narrow, &[("x", "T-1"), ("z", "T-2")]);
    }

    #[test]
    fn leading_blank_trim_shifts_link_segments() {
        let out = linked("&#32;\n\n[T-1](ticket:T-1)", "", 80);
        assert_eq!(lines_text(&out.lines), vec!["T-1"]);
        assert_segs_match(&out, &[("T-1", "T-1")]);
        assert_eq!(out.links[0].line, 0);
    }

    #[test]
    fn inline_linked_and_wrap_tagged_spans_apply_prefixes() {
        let (spans, targets) = render_inline_markdown_linked(
            "NEEDS YOUR INPUT [T-42](ticket:T-42)",
            MarkdownOptions::default(),
        );
        assert_eq!(targets, vec!["T-42"]);
        assert_eq!(
            spans
                .iter()
                .map(|t| t.span.content.as_ref())
                .collect::<String>(),
            "NEEDS YOUR INPUT T-42"
        );
        assert_eq!(spans.last().unwrap().link, Some(0));

        let WrappedRows {
            lines, segs, meta, ..
        } = wrap_tagged_spans(spans, vec![Span::raw("> ")], vec![Span::raw("  ")], 14, 0);
        assert_eq!(meta[1], RowMeta::soft(2, " "));
        assert_eq!(lines_text(&lines), vec!["> NEEDS YOUR", "  INPUT T-42"]);
        assert_eq!(
            segs,
            vec![LinkSeg {
                line: 1,
                col: 8,
                width: 4,
                link: 0
            }]
        );
        assert_eq!(seg_text(&lines, &segs[0]), "T-42");

        // The untagged wrapper still reports plain spans.
        let plain = render_inline_markdown("[T-42](ticket:T-42)", MarkdownOptions::default());
        assert_eq!(spans_text(&plain), "T-42");
    }

    #[test]
    fn block_style_overrides_list_marker_styles() {
        let style = BlockStyle {
            ordered_marker: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            bullet_marker: Style::default().fg(Color::Magenta),
        };
        let out = render_markdown_linked_styled(
            "1. one\n\n- two",
            "",
            80,
            MarkdownOptions::default(),
            style,
        );
        assert_eq!(lines_text(&out.lines), vec!["1. one", "", "• two"]);
        assert_eq!(out.lines[0].spans[0].style, style.ordered_marker);
        assert_eq!(out.lines[2].spans[0].style, style.bullet_marker);

        let default = linked("1. one", "", 80);
        assert_eq!(default.lines[0].spans[0].style.fg, Some(Color::DarkGray));
    }

    #[test]
    fn linked_lines_append_offsets_lines_and_links() {
        let mut a = linked("[a](ticket:T-1)", "", 80);
        a.push_line(Line::from("plain"));
        a.append(linked("x\n\n[b](ticket:T-2)", "", 80));
        assert_eq!(a.targets, vec!["T-1", "T-2"]);
        assert_segs_match(&a, &[("a", "T-1"), ("b", "T-2")]);
        assert_eq!(a.links[1].line, 4);
        assert_eq!(a.links[1].link, 1);
        assert!(
            LinkedLines::from_lines(vec![Line::from("x")])
                .links
                .is_empty()
        );
    }

    // --- T-83: `#general` briefing sections ---------------------------------------------------

    fn crlf(s: &str) -> String {
        s.replace('\n', "\r\n")
    }

    #[test]
    fn briefing_mask_marks_every_line_of_multiline_and_block_literal_constructs() {
        let cases: &[(&str, &[bool])] = &[
            // Multi-line code span opening on a marker line.
            ("FYI `\n[T-42](ticket:T-42)\n`", &[true, true, true]),
            // Multi-line link opening on a marker line.
            ("FYI [long\nlabel](ticket:T-42)", &[true, true]),
            // Code span closing on a marker line.
            ("a `x\nFYI y`", &[true, true]),
            // Link whose `[` is on the line before the marker.
            ("x [long\nFYI label](ticket:T-42)", &[true, true]),
            // Fences: every line, including the fence lines.
            ("x\n\n```\nFYI x\n```\n", &[false, false, true, true, true]),
            // Indented code, even a single line, with or without a final newline.
            ("    FYI\n", &[true]),
            ("    FYI", &[true]),
            ("    FYI [T-42](ticket:T-42)\n", &[true]),
            (
                "NEEDS YOUR INPUT\n1. x\n\n       FYI [T-42](ticket:T-42)\n",
                &[false, false, false, true],
            ),
            // HTML blocks.
            (
                "<div>\nFYI [T-42](ticket:T-42)\n</div>\n",
                &[true, true, true],
            ),
            // Setext heading.
            ("FYI\n---", &[true, true]),
            // Single-line constructs keep a marker line eligible.
            ("FYI [T-42](ticket:T-42)", &[false]),
            ("NEEDS YOUR INPUT **x** [T-7](ticket:T-7) `c`", &[false]),
            // Paragraph continuation is not masked (it splits as before).
            ("para\nFYI: x", &[false, false]),
            ("", &[]),
        ];
        for (input, expected) in cases {
            assert_eq!(
                briefing_marker_ineligible_lines(input),
                expected.to_vec(),
                "{input:?}"
            );
            assert_eq!(
                briefing_marker_ineligible_lines(&crlf(input)),
                expected.to_vec(),
                "CRLF {input:?}"
            );
        }
    }

    fn has_heading(out: &LinkedLines, color: Color) -> bool {
        out.lines.iter().any(|l| {
            l.spans
                .iter()
                .any(|s| s.style.fg == Some(color) && s.style.add_modifier.contains(Modifier::BOLD))
        })
    }

    fn briefing_text(out: &LinkedLines) -> String {
        lines_text(&out.lines).join("\n")
    }

    #[test]
    fn briefing_heading_links_are_parsed_and_styled() {
        let out = render_briefing_linked(
            "NEEDS YOUR INPUT [T-42](ticket:T-42)\n1. a\n\nFYI [T-7](ticket:T-7)\n- b",
            80,
            Tz::UTC,
        );
        assert_eq!(out.targets, vec!["T-42", "T-7"]);
        assert_segs_match(&out, &[("T-42", "T-42"), ("T-7", "T-7")]);
        for (seg, color) in out.links.iter().zip([Color::Red, Color::Cyan]) {
            let line = &out.lines[seg.line];
            let head = style_at(line, 0).unwrap();
            assert_eq!(head.fg, Some(color), "{:?}", line_text(line));
            assert!(head.add_modifier.contains(Modifier::BOLD));
            let link = style_at(line, seg.col).unwrap();
            assert!(
                link.add_modifier
                    .contains(Modifier::BOLD | Modifier::UNDERLINED)
            );
        }
        assert_eq!(
            lines_text(&out.lines),
            vec!["NEEDS YOUR INPUT T-42", "  1. a", "", "FYI T-7", "  • b"]
        );
    }

    #[test]
    fn briefing_multiline_code_span_from_a_marker_line_never_links_or_splits() {
        // Regression (a): with and without a preceding NEEDS section.
        for input in [
            "NEEDS YOUR INPUT\n1. x\nFYI `\n[T-42](ticket:T-42)\n`",
            "FYI `\n[T-42](ticket:T-42)\n`",
        ] {
            let out = render_briefing_linked(input, 80, Tz::UTC);
            assert!(out.targets.is_empty() && out.links.is_empty(), "{input:?}");
            assert!(!has_heading(&out, Color::Cyan), "{input:?}");
            let text = briefing_text(&out);
            assert!(text.contains("FYI [T-42](ticket:T-42)"), "{text}");
        }
    }

    #[test]
    fn briefing_multiline_link_from_a_marker_line_stays_one_link() {
        // Regression (b).
        let out = render_briefing_linked(
            "NEEDS YOUR INPUT\n1. x\n\nFYI [long\nlabel](ticket:T-42) tail",
            80,
            Tz::UTC,
        );
        assert_eq!(out.targets, vec!["T-42"]);
        assert!(out.links.iter().all(|s| s.link == 0));
        assert_segs_match(&out, &[("long", "T-42"), ("label", "T-42")]);
        assert!(!has_heading(&out, Color::Cyan));
        assert!(has_heading(&out, Color::Red));

        let preamble = render_briefing_linked("NEEDS YOUR INPUT [a\nb](ticket:T-42)", 80, Tz::UTC);
        assert_eq!(preamble.targets, vec!["T-42"]);
        assert_segs_match(&preamble, &[("a", "T-42"), ("b", "T-42")]);
        assert!(!has_heading(&preamble, Color::Red));
    }

    #[test]
    fn briefing_single_line_indented_code_is_never_a_heading_or_link() {
        // Regression (c): standalone and inside a NEEDS section.
        for input in [
            "    FYI [T-42](ticket:T-42)\n",
            "NEEDS YOUR INPUT\n1. x\n\n       FYI [T-42](ticket:T-42)\n",
        ] {
            let out = render_briefing_linked(input, 80, Tz::UTC);
            assert!(out.targets.is_empty() && out.links.is_empty(), "{input:?}");
            assert!(!has_heading(&out, Color::Cyan), "{input:?}");
            let text = briefing_text(&out);
            assert!(text.contains("│ FYI [T-42](ticket:T-42)"), "{text}");
        }
        let out = render_briefing_linked(
            "NEEDS YOUR INPUT\n1. x\n\n       FYI [T-42](ticket:T-42)\n",
            80,
            Tz::UTC,
        );
        assert!(has_heading(&out, Color::Red));
        let item = out
            .lines
            .iter()
            .find(|l| line_text(l).trim_start().starts_with("1."))
            .expect("numbered item");
        let marker = item
            .spans
            .iter()
            .find(|s| s.content.contains("1."))
            .unwrap();
        assert_eq!(marker.style.fg, Some(Color::Yellow));
        assert!(marker.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn briefing_cut_never_turns_paragraph_continuation_into_code() {
        // Regression (d): indented code cannot interrupt a paragraph, so the indented line
        // continues the marker's paragraph and the marker stays body text.
        for (input, color) in [
            ("FYI\n    [T-42](ticket:T-42)\n", Color::Cyan),
            ("NEEDS YOUR INPUT\n    [T-42](ticket:T-42)\n", Color::Red),
            ("FYI\n    [T-42](ticket:T-42)", Color::Cyan),
            (
                &crlf("NEEDS YOUR INPUT\n    [T-42](ticket:T-42)\n"),
                Color::Red,
            ),
        ] {
            let out = render_briefing_linked(input, 80, Tz::UTC);
            assert_eq!(out.targets, vec!["T-42"], "{input:?}");
            assert_segs_match(&out, &[("T-42", "T-42")]);
            assert!(!has_heading(&out, color), "{input:?}");
            assert!(!briefing_text(&out).contains("ticket:"), "{input:?}");
        }

        // An earlier, safe cut is kept.
        let out = render_briefing_linked(
            "NEEDS YOUR INPUT\n1. a\n\nFYI\n    [T-42](ticket:T-42)\n",
            80,
            Tz::UTC,
        );
        assert_eq!(out.targets, vec!["T-42"]);
        assert_segs_match(&out, &[("T-42", "T-42")]);
        assert!(has_heading(&out, Color::Red));
        assert!(!has_heading(&out, Color::Cyan));

        // Ordinary continuation lines still split under the heading.
        let out =
            render_briefing_linked("FYI\nThe build [T-7](ticket:T-7) merged.\n- b", 80, Tz::UTC);
        assert_eq!(
            lines_text(&out.lines),
            vec!["FYI", "  The build T-7 merged.", "  • b"]
        );
        assert!(has_heading(&out, Color::Cyan));
        assert_segs_match(&out, &[("T-7", "T-7")]);
    }

    #[test]
    fn briefing_sections_never_change_full_document_link_detection() {
        let corpus = [
            "NEEDS YOUR INPUT\n1. x\nFYI `\n[T-42](ticket:T-42)\n`",
            "FYI `\n[T-42](ticket:T-42)\n`",
            "NEEDS YOUR INPUT\n1. x\n\nFYI [long\nlabel](ticket:T-42) tail",
            "NEEDS YOUR INPUT [a\nb](ticket:T-42)",
            "a `x\nFYI y` [T-1](ticket:T-1)",
            "x [long\nFYI label](ticket:T-42)\nFYI [T-2](ticket:T-2)",
            "NEEDS INPUT\n```\nFYI [T-1](ticket:T-1)\n```\nFYI [T-2](ticket:T-2)",
            "FYI `[T-1](ticket:T-1)` and [T-2](ticket:T-2)",
            "FYI \\[T-1\\](ticket:T-1) [T-3](ticket:T-3)",
            "NEEDS YOUR INPUT *a\nFYI [T-1](ticket:T-1) b*",
            "NEEDS YOUR INPUT [T-42](ticket:T-42)\n1. a\n\nFYI [T-7](ticket:T-7)\n- b",
            "NEEDS YOUR INPUT\n1. see [T-1](ticket:T-1)\nFYI [T-2](ticket:T-2)\n- x",
            "    FYI [T-42](ticket:T-42)\n",
            "NEEDS YOUR INPUT\n1. x\n\n       FYI [T-42](ticket:T-42)\n",
            "<div>\nFYI [T-42](ticket:T-42)\n</div>\n",
            // Cuts that would change how the following lines parse.
            "FYI\n    [T-42](ticket:T-42)\n",
            "NEEDS YOUR INPUT\n    [T-42](ticket:T-42)\n",
            "NEEDS YOUR INPUT\n1. a\n\nFYI\n    [T-42](ticket:T-42)\n",
            "10. x\n\n    FYI\n\n    [T-1](ticket:T-1)",
            "FYI\n<foo>\n[T-1](ticket:T-1)",
            "NEEDS INPUT\n1. [x]\nFYI\n- y\n\n[x]: ticket:T-1",
            "FYI\n- a\n\nRECENTLY SHIPPED\n- [T-7: Fix](ticket:T-7) — done",
            "NEEDS YOUR INPUT\n1. x\n\nSHIPPED: [long\nlabel](ticket:T-42) tail",
            "RECENTLY SHIPPED\n    [T-42](ticket:T-42)\n",
            "FYI\n```\nRECENTLY SHIPPED [T-1](ticket:T-1)\n```\nSHIPPED\n- [T-2](ticket:T-2)",
        ];
        for input in corpus {
            let full = render_markdown_linked(input, "", 80, MarkdownOptions::default());
            let briefing = render_briefing_linked(input, 80, Tz::UTC);
            assert_eq!(briefing.targets, full.targets, "{input:?}");
            let seg_ids: Vec<&str> = briefing
                .links
                .iter()
                .map(|s| briefing.targets[s.link].as_str())
                .collect();
            for seg in &briefing.links {
                assert!(seg.line < briefing.lines.len(), "{input:?}");
            }
            assert!(
                seg_ids
                    .iter()
                    .all(|id| full.targets.iter().any(|t| t == id)),
                "{input:?}"
            );
        }
    }

    #[test]
    fn briefing_fences_inline_code_and_escapes_stay_literal() {
        let out = render_briefing_linked(
            "FYI\n```\n[T-42](ticket:T-42)\nFYI nope\n```\n- `[T-1](ticket:T-1)` and \\[T-2\\](ticket:T-2)",
            80,
            Tz::UTC,
        );
        assert!(out.links.is_empty() && out.targets.is_empty());
        let text = briefing_text(&out);
        assert!(text.contains("│ [T-42](ticket:T-42)"), "{text}");
        assert!(text.contains("│ FYI nope"), "{text}");
        assert!(
            text.contains("[T-1](ticket:T-1) and [T-2](ticket:T-2)"),
            "{text}"
        );
        // Only the real FYI marker is a heading.
        let headings = out
            .lines
            .iter()
            .filter(|l| style_at(l, 0).is_some_and(|s| s.fg == Some(Color::Cyan)))
            .count();
        assert_eq!(headings, 1, "{text}");
    }

    #[test]
    fn briefing_wraps_with_hanging_indent_and_section_marker_styles() {
        let out = render_briefing_linked(
            "NEEDS YOUR INPUT\n1. Decide on [the very long ticket label here](ticket:T-42) now\n\nFYI\n1. fyi item\n- bullet",
            30,
            Tz::UTC,
        );
        assert!(out.lines.iter().all(|l| l.width() <= 30));
        let parts: Vec<String> = out.links.iter().map(|s| seg_text(&out.lines, s)).collect();
        assert!(parts.len() >= 2, "{:?}", lines_text(&out.lines));
        assert_eq!(parts.join(" "), "the very long ticket label here");
        // Continuation rows hang under the item text (`  1. ` = 5 cells).
        assert!(out.links[1..].iter().all(|s| s.col == 5), "{:?}", out.links);

        let item = |prefix: &str| {
            out.lines
                .iter()
                .find(|l| line_text(l).starts_with(prefix))
                .unwrap_or_else(|| panic!("{prefix}: {:?}", lines_text(&out.lines)))
                .clone()
        };
        let needs_item = item("  1. Decide");
        assert_eq!(style_at(&needs_item, 2).unwrap().fg, Some(Color::Yellow));
        assert_eq!(style_at(&needs_item, 5).unwrap().fg, Some(Color::White));
        let fyi_item = item("  1. fyi");
        assert_eq!(style_at(&fyi_item, 2).unwrap().fg, Some(Color::DarkGray));
        assert_eq!(style_at(&fyi_item, 5).unwrap().fg, Some(Color::Gray));
    }

    #[test]
    fn briefing_shipped_section_renders_green_heading_gray_body_and_links() {
        let out = render_briefing_linked(
            "FYI\n- a\n\nRECENTLY SHIPPED\n- [12-09 16:01Z](time:2026-12-09T16:01Z) [T-7: Fix login](ticket:T-7) — shipped it\n1. ordered",
            120,
            Tz::Asia__Kolkata,
        );
        assert_eq!(
            lines_text(&out.lines),
            vec![
                "FYI",
                "  • a",
                "",
                "RECENTLY SHIPPED",
                "  • 12-09 21:31 T-7: Fix login — shipped it",
                "  1. ordered",
            ]
        );
        assert!(has_heading(&out, Color::Green));
        assert!(has_heading(&out, Color::Cyan));
        let heading = style_at(&out.lines[3], 0).unwrap();
        assert_eq!(heading.fg, Some(Color::Green));
        assert!(heading.add_modifier.contains(Modifier::BOLD));

        let bullet = &out.lines[4];
        assert_eq!(style_at(bullet, 2).unwrap().fg, Some(Color::DarkGray));
        let tail = line_text(bullet).find("— shipped").unwrap();
        let tail_col = line_text(bullet)[..tail].chars().count();
        assert_eq!(style_at(bullet, tail_col).unwrap().fg, Some(Color::Gray));
        let ordered = &out.lines[5];
        assert_eq!(style_at(ordered, 2).unwrap().fg, Some(Color::DarkGray));
        assert_eq!(style_at(ordered, 5).unwrap().fg, Some(Color::Gray));

        assert_eq!(out.targets, vec!["T-7"]);
        assert_segs_match(&out, &[("T-7: Fix login", "T-7")]);
    }

    #[test]
    fn briefing_shipped_prose_and_code_never_start_a_section() {
        let prose = render_briefing_linked("FYI\n- x\nShipped the fix", 80, Tz::UTC);
        assert!(!has_heading(&prose, Color::Green));
        assert!(briefing_text(&prose).contains("Shipped the fix"));

        for input in [
            "FYI\n```\nRECENTLY SHIPPED\n```",
            "FYI\n~~~\nSHIPPED: RECENTLY SHIPPED\n~~~",
            "    RECENTLY SHIPPED\n",
            "NEEDS YOUR INPUT\n1. x\n\n       RECENTLY SHIPPED\n",
        ] {
            let out = render_briefing_linked(input, 80, Tz::UTC);
            assert!(!has_heading(&out, Color::Green), "{input:?}");
            assert!(
                briefing_text(&out).contains("│ RECENTLY SHIPPED")
                    || briefing_text(&out).contains("│ SHIPPED: RECENTLY SHIPPED"),
                "{input:?}: {}",
                briefing_text(&out)
            );
        }

        let out = render_briefing_linked(
            "NEEDS YOUR INPUT\n1. x\n\nSHIPPED: [long\nlabel](ticket:T-42) tail",
            80,
            Tz::UTC,
        );
        assert_eq!(out.targets, vec!["T-42"]);
        assert!(out.links.iter().all(|s| s.link == 0));
        assert_segs_match(&out, &[("long", "T-42"), ("label", "T-42")]);
        assert!(!has_heading(&out, Color::Green));
        assert!(has_heading(&out, Color::Red));
    }

    #[test]
    fn briefing_preserves_blank_lines_before_markers_and_placeholder() {
        let tight = render_briefing_linked("NEEDS INPUT\n- a\nFYI\n- b", 80, Tz::UTC);
        assert_eq!(
            lines_text(&tight.lines),
            vec!["NEEDS INPUT", "  • a", "FYI", "  • b"]
        );
        let loose = render_briefing_linked("intro\n\nNEEDS INPUT\n- a\n\nFYI\n- b", 80, Tz::UTC);
        assert_eq!(
            lines_text(&loose.lines),
            vec!["  intro", "", "NEEDS INPUT", "  • a", "", "FYI", "  • b"]
        );

        for empty in ["", "  \n "] {
            let out = render_briefing_linked(empty, 80, Tz::UTC);
            assert_eq!(
                lines_text(&out.lines),
                vec![
                    "Nothing needs your input.",
                    "",
                    "The Director maintains this briefing with open questions, FYIs, and recently shipped changes.",
                ]
            );
            assert!(out.links.is_empty());
        }
    }

    // --- #1597: internal time links `[label](time:<instant>)` -------------------------------

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn linked_tz(md: &str, width: usize, tz: Tz) -> LinkedLines {
        render_markdown_linked(
            md,
            "",
            width,
            MarkdownOptions {
                display_tz: tz,
                ..Default::default()
            },
        )
    }

    #[test]
    fn time_link_instant_parses_rfc3339_and_minute_precision_utc() {
        let want = utc("2026-12-09T16:01:00Z");
        for dest in [
            "time:2026-12-09T16:01Z",
            "time:2026-12-09T16:01z",
            "time:2026-12-09T16:01:00Z",
            "time:2026-12-09T21:31:00+05:30",
            "TIME:2026-12-09T16:01Z",
            "Time:  2026-12-09T16:01Z  ",
            "time:\u{1b}[31m2026-12-09T16:01Z",
        ] {
            assert_eq!(time_link_instant(dest), Some(want), "{dest}");
        }
        assert_eq!(
            time_link_instant("time:2026-12-09T16:01:02.5Z"),
            Some(utc("2026-12-09T16:01:02.5Z"))
        );
    }

    #[test]
    fn time_link_instant_rejects_ambiguous_and_malformed_destinations() {
        for dest in [
            "time:",
            "time:   ",
            "time:2026-12-09",
            // Zone-less: the instant would be ambiguous, so a `Z` (or offset) is required.
            "time:2026-12-09T16:01",
            "time:2026-12-09T16:01:00",
            "time:2026-13-40T99:99Z",
            "time:2026-12-09T16:01ZZ",
            "time:garbage",
            // Control sequences are stripped like any URL's; nothing is left to parse.
            "time:\u{1b}[31m",
            "ticket:2026-12-09T16:01Z",
            "https://x/time:2026-12-09T16:01Z",
            "tim",
        ] {
            assert_eq!(time_link_instant(dest), None, "{dest:?}");
        }
    }

    #[test]
    fn format_time_link_localizes_date_and_time_across_zones_and_dst() {
        let at = utc("2026-12-09T16:01:00Z");
        assert_eq!(format_time_link(at, Tz::UTC), "12-09 16:01");
        assert_eq!(format_time_link(at, Tz::Asia__Kolkata), "12-09 21:31");
        assert_eq!(format_time_link(at, Tz::America__Toronto), "12-09 11:01");
        assert_eq!(
            format_time_link(utc("2026-07-01T16:01:00Z"), Tz::America__Toronto),
            "07-01 12:01"
        );
        assert_eq!(
            format_time_link(utc("2026-12-09T23:30:00Z"), Tz::Asia__Kolkata),
            "12-10 05:00"
        );
    }

    #[test]
    fn time_links_render_localized_metadata_without_suffix_or_targets() {
        let md = "- [12-09 16:01Z](time:2026-12-09T16:01Z) did X";
        for (tz, want) in [
            (Tz::UTC, "12-09 16:01 did X"),
            (Tz::Asia__Kolkata, "12-09 21:31 did X"),
        ] {
            let out = linked_tz(md, 80, tz);
            let text = lines_text(&out.lines);
            assert_eq!(text, vec![format!("• {want}")], "{tz}");
            assert!(!text[0].contains("(time:") && !text[0].contains('Z'));
            assert!(out.links.is_empty() && out.targets.is_empty());
            let col = text[0].find(&want[..5]).unwrap();
            let col = text[0][..col].chars().count();
            let style = style_at(&out.lines[0], col).unwrap();
            assert_eq!(style.fg, Some(Color::DarkGray));
            assert!(!style.add_modifier.contains(Modifier::UNDERLINED));
        }
    }

    #[test]
    fn time_link_label_contents_are_replaced_whole_on_one_row() {
        for label in [
            "old\nlabel",
            "old  \nlabel",
            "old\\\nlabel",
            "![alt](https://img.example/x.png) lbl",
            "`code` lbl",
            "<b>x</b> lbl",
            "@lead lbl",
            "**old** *label*",
        ] {
            let md = format!("before [{label}](time:2026-12-09T16:01Z) after");
            let out = linked_tz(&md, 120, Tz::Asia__Kolkata);
            let text = lines_text(&out.lines);
            assert_eq!(text, vec!["before 12-09 21:31 after"], "{label:?}");
            assert_eq!(text[0].matches("21:31").count(), 1);
            for leaked in [
                "old",
                "label",
                "alt",
                "img.example",
                "[image",
                "code",
                "<b>",
                "lbl",
                "@lead",
            ] {
                assert!(!text[0].contains(leaked), "{label:?} leaked {leaked}");
            }
            assert!(out.targets.is_empty() && out.links.is_empty(), "{label:?}");
        }
    }

    #[test]
    fn malformed_time_links_render_their_label_as_plain_text() {
        let out = linked_tz(
            "before [old\nlabel](time:nope) after",
            120,
            Tz::Asia__Kolkata,
        );
        assert_eq!(lines_text(&out.lines), vec!["before old", "label after"]);
        assert!(out.links.is_empty() && out.targets.is_empty());

        for dest in [
            "time:",
            "<time:   >",
            "time:2026-13-40T99:99Z",
            "time:2026-12-09",
            "time:2026-12-09T16:01",
            "time:garbage",
        ] {
            let md = format!("- [12-09 16:01Z]({dest}) did X");
            let out = linked_tz(&md, 80, Tz::Asia__Kolkata);
            let text = lines_text(&out.lines);
            assert_eq!(text, vec!["• 12-09 16:01Z did X"], "{dest:?}");
            assert!(out.links.is_empty() && out.targets.is_empty());
            let style = style_at(&out.lines[0], 2).unwrap();
            assert_ne!(style.fg, Some(Color::Cyan), "{dest:?}");
            assert!(!style.add_modifier.contains(Modifier::UNDERLINED));
        }
    }

    #[test]
    fn legacy_and_literal_time_text_is_never_localized() {
        let legacy = "- [12-09 16:01Z] did X";
        for tz in [Tz::UTC, Tz::Asia__Kolkata] {
            assert_eq!(
                lines_text(&linked_tz(legacy, 80, tz).lines),
                vec!["• [12-09 16:01Z] did X"]
            );
        }
        let literal = "`[a](time:2026-12-09T16:01Z)` and \\[b\\](time:2026-12-09T16:01Z)\n\n```\n[c](time:2026-12-09T16:01Z)\n```";
        let text = lines_text(&linked_tz(literal, 120, Tz::Asia__Kolkata).lines).join("\n");
        assert_eq!(
            text.matches("(time:2026-12-09T16:01Z)").count(),
            3,
            "{text}"
        );
        assert!(!text.contains("21:31"));
    }

    #[test]
    fn time_links_keep_enclosing_modifiers_and_render_empty_labels() {
        let out = linked_tz("**at [x](time:2026-12-09T16:01Z)**", 80, Tz::UTC);
        assert_eq!(lines_text(&out.lines), vec!["at 12-09 16:01"]);
        let style = style_at(&out.lines[0], 3).unwrap();
        assert_eq!(style.fg, Some(Color::DarkGray));
        assert!(style.add_modifier.contains(Modifier::BOLD));

        let out = linked_tz("at [](time:2026-12-09T16:01Z).", 80, Tz::Asia__Kolkata);
        assert_eq!(lines_text(&out.lines), vec!["at 12-09 21:31."]);
    }

    #[test]
    fn inline_renderer_replaces_time_labels_without_stray_spaces() {
        let opts = MarkdownOptions {
            display_tz: Tz::Asia__Kolkata,
            ..Default::default()
        };
        let (spans, targets) =
            render_inline_markdown_linked("a [old\nlabel](time:2026-12-09T16:01Z) b", opts);
        let text: String = spans.iter().map(|t| t.span.content.as_ref()).collect();
        assert_eq!(text, "a 12-09 21:31 b");
        assert!(targets.is_empty() && spans.iter().all(|t| t.link.is_none()));
    }

    #[test]
    fn briefing_localizes_time_links_in_headings_and_bodies() {
        let input = "NEEDS YOUR INPUT [12-09 16:11Z](time:2026-12-09T16:11Z)\n1. Defaulting to A at [12-09 16:11Z](time:2026-12-09T16:11Z) (10m) unless you say otherwise.\n\nFYI\n- [12-09 16:01Z](time:2026-12-09T16:01Z) merged X";
        let out = render_briefing_linked(input, 120, Tz::Asia__Kolkata);
        assert_eq!(
            lines_text(&out.lines),
            vec![
                "NEEDS YOUR INPUT 12-09 21:41",
                "  1. Defaulting to A at 12-09 21:41 (10m) unless you say otherwise.",
                "",
                "FYI",
                "  • 12-09 21:31 merged X",
            ]
        );
        assert!(has_heading(&out, Color::Red) && has_heading(&out, Color::Cyan));
        assert!(out.links.is_empty() && out.targets.is_empty());
    }

    // --- Copy metadata (selection) -------------------------------------------------------

    use crate::tui::selection::{SelPoint, assemble, finish_text, selection_text};

    fn wrap_raw(src: &str, width: usize, preserve: bool) -> WrappedRows {
        wrap_tagged_impl(
            vec![TaggedSpan::plain(Span::raw(src.to_string()))],
            Vec::new(),
            Vec::new(),
            width,
            preserve,
            0,
        )
    }

    fn sp(row: usize, col: u16) -> SelPoint {
        SelPoint { row, col }
    }

    fn copy(w: &WrappedRows, a: SelPoint, b: SelPoint) -> String {
        selection_text(&w.lines, &w.meta, a, b)
    }

    fn end_of(w: &WrappedRows) -> SelPoint {
        sp(w.lines.len() - 1, u16::MAX)
    }

    /// Full-range forward and reverse copies both equal the source (trailing ws trimmed).
    fn assert_roundtrip(src: &str, width: usize, preserve: bool) {
        let w = wrap_raw(src, width, preserve);
        assert_eq!(w.lines.len(), w.meta.len());
        let expected = finish_text(src);
        let fwd = copy(&w, sp(0, 0), end_of(&w));
        let rev = copy(&w, end_of(&w), sp(0, 0));
        assert_eq!(
            fwd,
            expected,
            "forward {src:?} @ {width} preserve={preserve}: {:?}",
            lines_text(&w.lines)
        );
        assert_eq!(
            rev, expected,
            "reverse {src:?} @ {width} preserve={preserve}"
        );
    }

    #[test]
    fn wrapped_rows_round_trip_byte_exact() {
        // A whitespace run broken inside the run.
        assert_roundtrip("a    b", 3, false);
        // A pending run at the break plus continuation-leading whitespace.
        assert_roundtrip("aaaa   bbbb    cc", 5, false);
        // NBSP and ideographic space at a break.
        assert_roundtrip("a\u{a0}b", 2, false);
        assert_roundtrip("ab\u{3000}cd", 3, false);
        // A CJK wide char at the boundary.
        assert_roundtrip("ab漢字", 3, false);
        // Combining marks and a ZWJ emoji.
        assert_roundtrip("cafe\u{301} 👩\u{200d}💻 ok", 4, false);
        // A mid-word split drops nothing.
        let w = wrap_raw("abcdefgh", 3, false);
        assert!(
            w.meta[1..]
                .iter()
                .all(|m| m.sep.is_empty() && m.join == RowJoin::Soft)
        );
        assert_roundtrip("abcdefgh", 3, false);
    }

    #[test]
    fn preserved_indent_wider_than_the_row_keeps_its_excess_as_lead() {
        // A gutter-free raw line with a 12-space indent at width 8: 8 cells render, 4 are lead.
        let src = format!("{}foo", " ".repeat(12));
        let w = wrap_raw(&src, 8, true);
        assert_eq!(&*w.meta[0].lead, "    ");
        assert_eq!(copy(&w, sp(0, 0), end_of(&w)), src);
        assert_eq!(copy(&w, end_of(&w), sp(0, 0)), src);
        // A start inside the indent copies the rendered indent from there on, and no lead.
        assert_eq!(
            copy(&w, sp(0, 3), end_of(&w)),
            format!("{}foo", " ".repeat(5))
        );
        // A single whitespace cell at col 0: lead + " " internally, nothing copied.
        assert_eq!(assemble(&w.lines, &w.meta, sp(0, 0), sp(0, 0)), "     ");
        assert_eq!(copy(&w, sp(0, 0), sp(0, 0)), "");
    }

    #[test]
    fn dropped_leading_whitespace_is_lead_on_a_gutter_free_first_row() {
        let src = "    foo bar";
        let w = wrap_raw(src, 8, false);
        assert_eq!(&*w.meta[0].lead, "    ");
        assert_eq!(copy(&w, sp(0, 0), end_of(&w)), src);
        assert_eq!(copy(&w, end_of(&w), sp(0, 0)), src);
        assert_eq!(copy(&w, sp(0, 1), end_of(&w)), "oo bar");
        assert_eq!(assemble(&w.lines, &w.meta, sp(0, 0), sp(0, 0)), "    f");
    }

    #[test]
    fn gutter_rows_clamp_starts_and_only_the_first_content_cell_copies_lead() {
        let w = wrap_tagged_impl(
            vec![TaggedSpan::plain(Span::raw(" hi"))],
            vec![Span::raw("  ")],
            vec![Span::raw("  ")],
            20,
            false,
            2,
        );
        assert_eq!(lines_text(&w.lines), vec!["  hi"]);
        assert_eq!(w.meta[0].gutter, 2);
        assert_eq!(copy(&w, sp(0, 0), sp(0, 9)), " hi");
        assert_eq!(copy(&w, sp(0, 3), sp(0, 9)), "i");
    }

    #[test]
    fn sep_is_copied_only_when_a_selection_crosses_the_break() {
        let w = wrap_tagged_impl(
            vec![TaggedSpan::plain(Span::raw("a    b"))],
            vec![Span::raw("  ")],
            vec![Span::raw("  ")],
            4,
            false,
            2,
        );
        assert_eq!(lines_text(&w.lines), vec!["  a", "  b"]);
        assert_eq!(copy(&w, sp(0, 2), sp(1, 2)), "a    b");
        assert_eq!(copy(&w, sp(1, 2), sp(1, 2)), "b");
        assert_eq!(copy(&w, sp(0, 2), sp(1, 1)), "a");
    }

    fn copy_all(out: &LinkedLines) -> String {
        selection_text(
            &out.lines,
            &out.meta,
            sp(0, 0),
            sp(out.lines.len() - 1, u16::MAX),
        )
    }

    #[test]
    fn code_blocks_copy_code_without_bars_or_padding() {
        let out = linked(
            "```rust\nfn main() {\n\n    let long_line = 1;\n}\n```",
            "  ",
            14,
        );
        assert!(
            lines_text(&out.lines)
                .iter()
                .any(|l| l.contains("│ long_line")),
            "{:?}",
            lines_text(&out.lines)
        );
        assert_eq!(
            copy_all(&out),
            "rust\nfn main() {\n\n    let long_line = 1;\n}"
        );
    }

    #[test]
    fn html_blocks_copy_losslessly() {
        let src = "<div>\n  <p>hi</p>\n</div>";
        let out = linked(src, "", 40);
        assert_eq!(copy_all(&out), src);
    }

    #[test]
    fn quotes_and_lists_keep_first_row_markers_and_drop_hanging_prefixes() {
        let out = linked("- item one wraps here\n  - nested item", "  ", 14);
        assert_eq!(copy_all(&out), "• item one wraps here\n  • nested item");
        let out = linked("> quoted text that wraps", "", 12);
        assert!(out.lines.len() > 1);
        assert_eq!(copy_all(&out), "▎ quoted text that wraps");
    }

    #[test]
    fn finish_trims_blank_edges_keeping_meta_and_links_aligned() {
        let out = linked("\n\n> \n\n[T-1](ticket:T-1) text\n\n", "  ", 30);
        assert_eq!(out.lines.len(), out.meta.len());
        assert!(out.links.iter().all(|seg| seg.line < out.lines.len()));
        assert_eq!(out.meta[0].join, RowJoin::Hard);

        let mut a = LinkedLines::from_lines(vec![Line::from("x")]);
        a.append(linked("one two three four", "", 6));
        a.push_line(Line::from("y"));
        assert_eq!(a.lines.len(), a.meta.len());
    }

    #[test]
    fn copy_round_trip_fuzz() {
        // Deterministic LCG over whitespace-heavy, wide, combining and ZWJ text.
        const PIECES: [&str; 10] = [
            "a",
            "bc",
            " ",
            "  ",
            "\u{a0}",
            "漢",
            "e\u{301}",
            "👩\u{200d}💻",
            "\u{3000}",
            "word",
        ];
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize
        };
        for _ in 0..2000 {
            let len = next() % 12;
            let src: String = (0..len).map(|_| PIECES[next() % PIECES.len()]).collect();
            let width = 1 + next() % 40;
            let preserve = next() % 2 == 0;
            assert_roundtrip(&src, width, preserve);
        }
    }
}
