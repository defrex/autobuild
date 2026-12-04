//! CommonMark + GFM Markdown renderer for the native Mission Control TUI.
//!
//! Converts Markdown message bodies, pinned summaries, and inline Briefing text
//! into width-bounded, Mission-Control-styled [`ratatui::text::Line`]s and
//! [`ratatui::text::Span`]s using `pulldown-cmark` (`default-features = false`).

use std::ops::Range;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::board::queries::extract_mention_token;

use super::data::sanitize_log_line;

/// Options controlling Markdown rendering style and mention highlighting.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MarkdownOptions<'a> {
    pub base_style: Style,
    /// When `Some`, only `@handle` tokens whose handle appears in this slice are
    /// highlighted (matching Board `Message.mentions` routing). When `None`, any
    /// syntactically routable `@handle` is highlighted.
    pub allowed_mentions: Option<&'a [String]>,
}

fn parser_options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS
}

/// Renders CommonMark + GFM Markdown into width-bounded, Mission-Control-styled
/// ratatui lines.
///
/// Every emitted line is pre-wrapped on grapheme boundaries with wrap-point
/// whitespace dropped so `line.width() <= available_width` (for any viewport
/// wide enough to hold a single grapheme) and container prefixes (reply indent,
/// blockquote bars, list hanging indents, code block bars) stay aligned.
pub(crate) fn render_markdown_lines(
    input: &str,
    base_indent: &str,
    available_width: usize,
    opts: MarkdownOptions<'_>,
) -> Vec<Line<'static>> {
    if input.trim().is_empty() {
        return Vec::new();
    }

    let width = available_width.max(1);
    let mut renderer = BlockRenderer::new(input, base_indent, width, opts);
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
pub(crate) fn render_inline_markdown(input: &str, opts: MarkdownOptions<'_>) -> Vec<Span<'static>> {
    if input.is_empty() {
        return Vec::new();
    }
    if input.trim().is_empty() {
        let clean = sanitize_log_line(input);
        return if clean.is_empty() {
            Vec::new()
        } else {
            vec![Span::styled(clean, opts.base_style)]
        };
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

    let mut spans = state.finish();
    strip_inline_sentinel(&mut spans);
    spans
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

fn strip_inline_sentinel(spans: &mut Vec<Span<'static>>) {
    let Some(first) = spans.first_mut() else {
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
    },
    Literal {
        text: String,
        style: Style,
    },
}

struct SanitizedSegment {
    text: String,
    style: Style,
    char_src_offsets: Vec<Option<usize>>,
    scan_mentions: bool,
}

#[derive(Debug, Clone)]
struct LinkFrame {
    dest_url: String,
    label_text: String,
    is_image: bool,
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
        self.link_stack.iter().any(|f| f.is_image)
    }

    fn in_link(&self) -> bool {
        self.link_stack.iter().any(|f| !f.is_image)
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
        if self.in_link() {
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
                self.link_stack.push(LinkFrame {
                    dest_url: dest_url.into_string(),
                    label_text: String::new(),
                    is_image: false,
                });
            }
            Tag::Image { dest_url, .. } => {
                self.link_stack.push(LinkFrame {
                    dest_url: dest_url.into_string(),
                    label_text: String::new(),
                    is_image: true,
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
                    let clean_url = sanitize_log_line(&frame.dest_url);
                    let url_trimmed = clean_url.trim();
                    let label_clean = sanitize_log_line(&frame.label_text);
                    let label_trimmed = label_clean.trim();
                    if self.in_image() {
                        if let Some(img) = self.link_stack.iter_mut().rev().find(|f| f.is_image) {
                            img.label_text.push_str(if label_trimmed.is_empty() {
                                url_trimmed
                            } else {
                                label_trimmed
                            });
                        }
                        return;
                    }
                    if label_trimmed.is_empty() && !url_trimmed.is_empty() {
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
        if self.in_image() {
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
        });
    }

    fn push_code(&mut self, code: &str) {
        if let Some(frame) = self.link_stack.last_mut() {
            frame.label_text.push_str(code);
        }
        if self.in_image() {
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
        });
    }

    fn push_literal(&mut self, text: &str, style: Style) {
        if text.is_empty() {
            return;
        }
        self.pieces.push(InlinePiece::Literal {
            text: text.to_string(),
            style,
        });
    }

    fn take_spans(&mut self) -> Vec<Span<'static>> {
        let pieces = std::mem::take(&mut self.pieces);
        let _ = self.take_buffered_range();
        resolve_inline_pieces(pieces, self.source, self.opts.allowed_mentions)
    }

    fn finish(mut self) -> Vec<Span<'static>> {
        self.take_spans()
    }
}

fn resolve_inline_pieces(
    pieces: Vec<InlinePiece>,
    source: &str,
    allowed_mentions: Option<&[String]>,
) -> Vec<Span<'static>> {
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
            InlinePiece::Literal { text, style } => {
                let clean = sanitize_log_line(text);
                if !clean.is_empty() {
                    segments.push(SanitizedSegment {
                        text: clean,
                        style: *style,
                        char_src_offsets: Vec::new(),
                        scan_mentions: false,
                    });
                }
                idx += 1;
            }
            InlinePiece::Text {
                style,
                scan_mentions,
                ..
            } => {
                let run_style = *style;
                let run_scan = *scan_mentions;
                let mut raw_chars: Vec<(char, Option<usize>)> = Vec::new();
                while idx < pieces.len() {
                    match &pieces[idx] {
                        InlinePiece::Text {
                            text,
                            style: s,
                            exact_source_range,
                            scan_mentions: sm,
                        } if *s == run_style && *sm == run_scan => {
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
                    });
                }
            }
        }
    }

    // Step 2: Emit spans with Board-parity `@mention` highlighting across span boundaries.
    let mut out: Vec<Span<'static>> = Vec::new();
    for (seg_idx, seg) in segments.iter().enumerate() {
        if !seg.scan_mentions || !seg.text.contains('@') {
            push_merged_span(&mut out, &seg.text, seg.style);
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
                push_merged_span(&mut out, &seg.text[start_byte..end_byte], seg.style);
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
                        push_merged_span(&mut out, &token[..rel_range.start], seg.style);
                    }
                    push_merged_span(
                        &mut out,
                        &token[rel_range.start..rel_range.end],
                        mention_style,
                    );
                    if rel_range.end < token.len() {
                        push_merged_span(&mut out, &token[rel_range.end..], seg.style);
                    }
                } else {
                    push_merged_span(&mut out, token, seg.style);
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
    header: Vec<Vec<Span<'static>>>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
    in_head: bool,
    current_row: Vec<Vec<Span<'static>>>,
}

struct BlockRenderer<'a> {
    source: &'a str,
    base_indent: String,
    available_width: usize,
    base_style: Style,
    lines: Vec<Line<'static>>,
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
    ) -> Self {
        Self {
            source,
            base_indent: sanitize_log_line(base_indent),
            available_width,
            base_style: opts.base_style,
            lines: Vec::new(),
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
        if self.lines.is_empty() {
            return;
        }
        let last_bq_idx = self
            .containers
            .iter()
            .rposition(|c| matches!(c, ContainerFrame::BlockQuote { .. }));
        let Some(bq_idx) = last_bq_idx else {
            self.lines.push(Line::from(""));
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
        self.lines.push(Line::from(clamped));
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
        let wrapped = wrap_styled_spans(
            spans,
            first_prefix,
            cont_prefix,
            self.available_width,
            false,
        );
        self.lines.extend(wrapped);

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
                if self.table.is_some() {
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
                        Span::styled(format!("{n}. "), Style::default().fg(Color::DarkGray))
                    } else {
                        Span::styled("• ", Style::default().fg(Color::DarkGray))
                    }
                } else {
                    Span::styled("• ", Style::default().fg(Color::DarkGray))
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
                    self.lines.push(Line::from(clamped));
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

        if !lang.is_empty() {
            let (first_prefix, cont_prefix) = self.build_prefixes(Some(bar.clone()));
            let lang_span = Span::styled(
                lang,
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            );
            self.lines.extend(wrap_styled_spans(
                vec![lang_span],
                first_prefix,
                cont_prefix,
                self.available_width,
                false,
            ));
        }

        let body = raw.strip_suffix('\n').unwrap_or(&raw);
        let body = body.strip_suffix('\r').unwrap_or(body);

        if body.is_empty() {
            if self.lines.is_empty()
                || matches!(
                    self.containers.last(),
                    Some(ContainerFrame::ListItem {
                        marker_emitted: false,
                        ..
                    })
                )
            {
                let (first_prefix, _) = self.build_prefixes(Some(bar));
                self.lines.push(Line::from(clamp_prefix_spans(
                    first_prefix,
                    self.available_width,
                )));
            }
        } else {
            let code_style = Style::default().fg(Color::Yellow);
            for raw_line in body.split('\n') {
                let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                let clean = sanitize_log_line(raw_line);
                let (first_prefix, cont_prefix) = self.build_prefixes(Some(bar.clone()));
                if clean.trim().is_empty() {
                    // Empty code line: emit bar without trailing spaces.
                    let mut p = first_prefix;
                    if let Some(last) = p.last_mut()
                        && last.content == "│ "
                    {
                        last.content = "│".into();
                    }
                    self.lines
                        .push(Line::from(clamp_prefix_spans(p, self.available_width)));
                } else {
                    self.lines.extend(wrap_styled_spans(
                        vec![Span::styled(clean, code_style)],
                        first_prefix,
                        cont_prefix,
                        self.available_width,
                        true,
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
                self.lines.extend(wrap_styled_spans(
                    vec![Span::styled(clean, style)],
                    first_prefix,
                    cont_prefix,
                    self.available_width,
                    false,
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
        self.lines.push(Line::from(spans));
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
            col_widths[c] = col_widths[c].max(spans_width(cell));
        }
        for row in &table.rows {
            for (c, cell) in row.iter().enumerate() {
                col_widths[c] = col_widths[c].max(spans_width(cell));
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
        let emit_row = |out_lines: &mut Vec<Line<'static>>,
                        is_first_line: &mut bool,
                        cells: &[Vec<Span<'static>>],
                        is_header: bool| {
            let wrapped_cols: Vec<Vec<Vec<Span<'static>>>> = cells
                .iter()
                .enumerate()
                .map(|(c, cell)| {
                    let styled_cell: Vec<Span<'static>> = if is_header {
                        cell.iter()
                            .map(|s| {
                                Span::styled(
                                    s.content.clone(),
                                    s.style.add_modifier(Modifier::BOLD),
                                )
                            })
                            .collect()
                    } else {
                        cell.clone()
                    };
                    wrap_styled_spans_inner(styled_cell, col_widths[c], col_widths[c], false)
                })
                .collect();

            let row_height = wrapped_cols.iter().map(Vec::len).max().unwrap_or(1).max(1);
            let sep_style = Style::default().fg(Color::DarkGray);

            for sub_y in 0..row_height {
                let mut line_spans = if *is_first_line {
                    *is_first_line = false;
                    first_prefix.clone()
                } else {
                    cont_prefix.clone()
                };

                for c in 0..num_cols {
                    if c > 0 {
                        line_spans.push(Span::styled(sep_str, sep_style));
                    }
                    let cell_line = wrapped_cols[c].get(sub_y).cloned().unwrap_or_default();
                    let w = spans_width(&cell_line);
                    let pad = col_widths[c].saturating_sub(w);
                    let (left_pad, right_pad) = match table.alignments[c] {
                        Alignment::Right => (pad, 0),
                        Alignment::Center => (pad / 2, pad - pad / 2),
                        Alignment::Left | Alignment::None => (0, pad),
                    };
                    if left_pad > 0 {
                        line_spans.push(Span::raw(" ".repeat(left_pad)));
                    }
                    line_spans.extend(cell_line);
                    if right_pad > 0 {
                        line_spans.push(Span::raw(" ".repeat(right_pad)));
                    }
                }
                out_lines.push(Line::from(line_spans));
            }
        };

        // Header row
        emit_row(
            &mut self.lines,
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
        self.lines.push(Line::from(rule_spans));

        // Body rows
        for row in &table.rows {
            emit_row(&mut self.lines, &mut is_first_table_line, row, false);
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
            let mut combined: Vec<Span<'static>> = Vec::new();
            for (c, cell) in row.iter().enumerate() {
                if c > 0 {
                    combined.push(Span::styled(" | ", Style::default().fg(Color::DarkGray)));
                }
                for s in cell {
                    let st = if is_header {
                        s.style.add_modifier(Modifier::BOLD)
                    } else {
                        s.style
                    };
                    push_merged_span(&mut combined, s.content.as_ref(), st);
                }
            }
            let fp = if !used_first {
                used_first = true;
                first_prefix.clone()
            } else {
                cont_prefix.clone()
            };
            self.lines.extend(wrap_styled_spans(
                combined,
                fp,
                cont_prefix.clone(),
                self.available_width,
                false,
            ));
        }
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        self.flush_inline_line(false);
        // Trim any stray leading or trailing blank lines.
        while self
            .lines
            .first()
            .is_some_and(|l| l.spans.iter().all(|s| s.content.trim().is_empty()))
        {
            self.lines.remove(0);
        }
        while self
            .lines
            .last()
            .is_some_and(|l| l.spans.iter().all(|s| s.content.trim().is_empty()))
        {
            self.lines.pop();
        }
        self.lines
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
fn wrap_styled_spans(
    spans: Vec<Span<'static>>,
    first_prefix: Vec<Span<'static>>,
    cont_prefix: Vec<Span<'static>>,
    available_width: usize,
    preserve_leading_indent: bool,
) -> Vec<Line<'static>> {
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

    if wrapped_rows.is_empty() {
        return vec![Line::from(eff_first)];
    }

    wrapped_rows
        .into_iter()
        .enumerate()
        .map(|(idx, row_spans)| {
            let mut line_spans = if idx == 0 {
                eff_first.clone()
            } else {
                eff_cont.clone()
            };
            for s in row_spans {
                push_merged_span(&mut line_spans, s.content.as_ref(), s.style);
            }
            Line::from(line_spans)
        })
        .collect()
}

/// Core grapheme-aware word wrapper producing rows of styled spans bounded by
/// `first_budget` (row 0) and `cont_budget` (rows 1..).
fn wrap_styled_spans_inner(
    spans: Vec<Span<'static>>,
    first_budget: usize,
    cont_budget: usize,
    preserve_leading_indent: bool,
) -> Vec<Vec<Span<'static>>> {
    struct OwnedGrapheme {
        symbol: String,
        style: Style,
        width: usize,
        is_ws: bool,
    }

    let mut graphemes: Vec<OwnedGrapheme> = Vec::new();
    for span in &spans {
        for g in span.styled_graphemes(Style::default()) {
            let w = Span::raw(g.symbol).width();
            let is_ws = !g.symbol.is_empty() && g.symbol.chars().all(char::is_whitespace);
            graphemes.push(OwnedGrapheme {
                symbol: g.symbol.to_string(),
                style: g.style,
                width: w,
                is_ws,
            });
        }
    }

    if graphemes.is_empty() {
        return Vec::new();
    }

    let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
    let mut cur_spans: Vec<Span<'static>> = Vec::new();
    let mut cur_w = 0usize;
    let mut pending_ws: Vec<(String, Style, usize)> = Vec::new();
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

    let mut i = 0usize;
    while i < graphemes.len() {
        if graphemes[i].is_ws {
            let start = i;
            while i < graphemes.len() && graphemes[i].is_ws {
                i += 1;
            }
            if !seen_non_ws && preserve_leading_indent && is_first {
                // Preserve code-block leading indentation on line 0 (clamping if wider than budget).
                let limit = budget_for(true);
                for g in &graphemes[start..i] {
                    if cur_w + g.width <= limit {
                        push_merged_span(&mut cur_spans, &g.symbol, g.style);
                        cur_w += g.width;
                    } else {
                        break;
                    }
                }
            } else if cur_w > 0 {
                // Defer whitespace until we know the next word fits on the same line.
                for g in &graphemes[start..i] {
                    pending_ws.push((g.symbol.clone(), g.style, g.width));
                    pending_ws_w += g.width;
                }
            }
            // Otherwise we are at the start of a line (cur_w == 0): drop leading wrap whitespace.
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
                for (sym, st, w) in pending_ws.drain(..) {
                    push_merged_span(&mut cur_spans, &sym, st);
                    cur_w += w;
                }
                pending_ws_w = 0;
                for g in &graphemes[start..i] {
                    push_merged_span(&mut cur_spans, &g.symbol, g.style);
                    cur_w += g.width;
                }
                continue;
            }

            if cur_w == 0 && word_w <= limit {
                pending_ws.clear();
                pending_ws_w = 0;
                for g in &graphemes[start..i] {
                    push_merged_span(&mut cur_spans, &g.symbol, g.style);
                    cur_w += g.width;
                }
                continue;
            }

            // Word does not fit on the current line.
            if cur_w > 0 {
                // Flush current line and drop `pending_ws` (no trailing/leading space at break).
                rows.push(std::mem::take(&mut cur_spans));
                cur_w = 0;
                pending_ws.clear();
                pending_ws_w = 0;
                is_first = false;

                let next_limit = budget_for(false);
                if word_w <= next_limit {
                    for g in &graphemes[start..i] {
                        push_merged_span(&mut cur_spans, &g.symbol, g.style);
                        cur_w += g.width;
                    }
                    continue;
                }
            }

            // Single word wider than an entire line: split cleanly on grapheme boundaries.
            pending_ws.clear();
            pending_ws_w = 0;
            for g in &graphemes[start..i] {
                let lim = budget_for(is_first);
                if cur_w > 0 && cur_w + g.width > lim {
                    rows.push(std::mem::take(&mut cur_spans));
                    cur_w = 0;
                    is_first = false;
                }
                push_merged_span(&mut cur_spans, &g.symbol, g.style);
                cur_w += g.width;
            }
        }
    }

    if !cur_spans.is_empty() {
        rows.push(cur_spans);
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
}
