//! Mouse text selection over the TUI's read-only text panes.
//!
//! Every selectable pane renders pre-wrapped rows (one [`Line`] is one visual row), and each
//! row carries a [`RowMeta`] describing how it maps back to source text: whether it starts a
//! logical line (`Hard`) or continues one (`Soft`), how many leading cells are never copied
//! (`gutter`), and the exact whitespace the wrapper dropped (`lead` / `sep`). Copying joins the
//! selected cells through that metadata, so soft-wrapped lines rejoin byte-exact and indents,
//! hanging prefixes and code bars stay out of the clipboard.
//!
//! Selections are anchored to content ([`Anchor`]: block id + block content hash + row within
//! the block), not to screen rows, so appends never move a selection while eviction, rewrites
//! and reflows cancel it (see `docs/design/interface.md`).

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

/// How a row joins the row above it when copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RowJoin {
    /// Starts a new logical line (joined with `\n`).
    #[default]
    Hard,
    /// Wrap continuation of the previous row (joined through `sep`).
    Soft,
}

/// Stable identity of a group of rows (one message, one transcript event, one pane, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct BlockId(pub u64);

/// The typed key a [`BlockId`] is hashed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockKey<'a> {
    /// A channel message's header and body.
    Msg(i64),
    /// The blank row before a channel message or transcript event.
    Gap(i64),
    /// A fixed, producer-named group of rows (placeholders, the agent prelude).
    Static(&'a str),
    /// A parsed transcript event: `(transcript epoch, absolute event index)`.
    Event(u32, u64),
    /// A raw transcript line: `(transcript epoch, absolute line index)`.
    Raw(u32, u64),
    /// The whole pane is one block (Pinned, issue body and meta, receipt).
    Whole,
}

impl BlockKey<'_> {
    pub fn id(self) -> BlockId {
        let mut h = DefaultHasher::new();
        self.hash(&mut h);
        BlockId(h.finish())
    }
}

/// Copy metadata of one rendered row.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RowMeta {
    pub join: RowJoin,
    /// Leading cells that are never copied (indent, hanging prefix, code bar).
    pub gutter: u16,
    /// Hard rows: leading whitespace the wrapper did not render (source = lead + row).
    pub lead: Box<str>,
    /// Soft rows: the exact graphemes dropped at the break (source = prev + sep + row).
    pub sep: Box<str>,
    /// Never copied (e.g. the transcript `────` divider).
    pub decor: bool,
    pub block: BlockId,
    pub row_in_block: u32,
}

impl RowMeta {
    pub fn hard(gutter: u16) -> Self {
        Self {
            gutter,
            ..Self::default()
        }
    }

    pub fn soft(gutter: u16, sep: &str) -> Self {
        Self {
            join: RowJoin::Soft,
            gutter,
            sep: sep.into(),
            ..Self::default()
        }
    }

    pub fn decor() -> Self {
        Self {
            decor: true,
            ..Self::default()
        }
    }
}

/// Sets `block` on every row in `meta` (row numbering is assigned later by
/// [`number_blocks`]).
pub fn set_block(meta: &mut [RowMeta], block: BlockId) {
    for m in meta {
        m.block = block;
    }
}

/// Renumbers `row_in_block` for each contiguous run of equal blocks.
pub fn number_blocks(meta: &mut [RowMeta]) {
    let mut prev: Option<BlockId> = None;
    let mut n = 0u32;
    for m in meta {
        if prev == Some(m.block) {
            n += 1;
        } else {
            n = 0;
            prev = Some(m.block);
        }
        m.row_in_block = n;
    }
}

/// A selectable pane. Pane identity includes what the pane shows, so a selection never
/// survives a switch to other content.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SelectPane {
    TicketMeta(String),
    TicketBody(String),
    FeedView(FeedViewKind),
    FeedPinned(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FeedViewKind {
    Receipt(String),
    Agent { turn: String, raw: bool },
    Channel(String),
}

/// A content-anchored selection endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Anchor {
    pub block: BlockId,
    pub block_hash: u64,
    pub row_in_block: u32,
    pub col: u16,
}

/// A resolved endpoint: absolute row in the pane and display column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SelPoint {
    pub row: usize,
    pub col: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelPhase {
    Dragging,
    Done { fingerprint: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSelection {
    pub pane: SelectPane,
    pub epoch: u64,
    pub text_width: u16,
    pub anchor: Anchor,
    pub head: Anchor,
    pub phase: SelPhase,
}

/// One selectable pane's geometry and **all** of its rows (not just the visible ones) from
/// the last frame.
#[derive(Debug, Clone)]
pub struct SelectableHit {
    pub pane: SelectPane,
    /// Presses inside this rect start a gesture in this pane.
    pub pane_rect: Rect,
    /// Where row 0 col 0 of the visible slice is drawn.
    pub text_rect: Rect,
    /// The row drawn at `text_rect.y` in this frame (drawing only; input uses the app's
    /// current pane top).
    pub scroll_top: usize,
    pub max_scroll: u16,
    pub rows: Vec<Line<'static>>,
    pub meta: Vec<RowMeta>,
}

/// One rendered grapheme of a row: its starting display column, width and text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub col: u16,
    pub width: u16,
    pub text: String,
}

/// The graphemes of `line` with their starting columns (zero-width graphemes share the
/// column of the next cell and are kept so combining marks are never lost).
pub fn row_cells(line: &Line<'_>) -> Vec<Cell> {
    let mut out: Vec<Cell> = Vec::new();
    let mut col = 0u16;
    for span in &line.spans {
        for g in span.styled_graphemes(Style::default()) {
            let w = Span::raw(g.symbol).width() as u16;
            out.push(Cell {
                col,
                width: w,
                text: g.symbol.to_string(),
            });
            col = col.saturating_add(w);
        }
    }
    out
}

/// Display width of a row.
pub fn row_width(line: &Line<'_>) -> u16 {
    line.width().min(u16::MAX as usize) as u16
}

/// Snaps `col` to the start column of the (wide) grapheme covering it. Columns past the end
/// of the row are kept as-is.
pub fn snap_col(line: &Line<'_>, col: u16) -> u16 {
    for c in row_cells(line) {
        if col >= c.col && col < c.col.saturating_add(c.width.max(1)) {
            return c.col;
        }
    }
    col
}

impl SelectableHit {
    /// Start row of `block`, if present.
    fn block_start(&self, block: BlockId) -> Option<usize> {
        self.meta.iter().position(|m| m.block == block)
    }

    fn block_rows(&self, block: BlockId) -> Option<std::ops::Range<usize>> {
        let start = self.block_start(block)?;
        let len = self.meta[start..]
            .iter()
            .take_while(|m| m.block == block)
            .count();
        Some(start..start + len)
    }

    /// Hash of a block's rows (text plus copy metadata). Decor rows contribute only their
    /// metadata, so an animated indicator never invalidates a selection.
    pub fn block_hash(&self, block: BlockId) -> Option<u64> {
        let range = self.block_rows(block)?;
        let mut h = DefaultHasher::new();
        for r in range {
            let m = &self.meta[r];
            m.join.hash(&mut h);
            m.gutter.hash(&mut h);
            m.lead.hash(&mut h);
            m.sep.hash(&mut h);
            m.decor.hash(&mut h);
            if !m.decor {
                for span in &self.rows[r].spans {
                    span.content.hash(&mut h);
                }
            }
            0xffu8.hash(&mut h);
        }
        Some(h.finish())
    }

    /// The anchor for the cell at absolute `row` / `col` (clamped into the pane's rows).
    pub fn anchor_at(&self, row: usize, col: u16) -> Option<Anchor> {
        if self.rows.is_empty() {
            return None;
        }
        let row = row.min(self.rows.len() - 1);
        let m = &self.meta[row];
        Some(Anchor {
            block: m.block,
            block_hash: self.block_hash(m.block)?,
            row_in_block: m.row_in_block,
            col: snap_col(&self.rows[row], col),
        })
    }

    /// Resolves `a` against these rows: the block must be present with the same hash.
    pub fn resolve(&self, a: &Anchor) -> Option<SelPoint> {
        let range = self.block_rows(a.block)?;
        if self.block_hash(a.block)? != a.block_hash {
            return None;
        }
        let row = range.start + a.row_in_block as usize;
        (row < range.end).then_some(SelPoint { row, col: a.col })
    }

    /// The selected text between two anchors (empty when they do not resolve).
    pub fn text_between(&self, a: &Anchor, b: &Anchor) -> Option<String> {
        let p = self.resolve(a)?;
        let q = self.resolve(b)?;
        Some(selection_text(&self.rows, &self.meta, p, q))
    }

    /// The word around `(row, col)`, as a `(start, end)` pair of points.
    pub fn word_at(&self, row: usize, col: u16) -> Option<(SelPoint, SelPoint)> {
        let line = self.rows.get(row)?;
        let gutter = self.meta[row].gutter;
        if self.meta[row].decor {
            return None;
        }
        let cells = row_cells(line);
        let idx = cells
            .iter()
            .position(|c| col >= c.col && col < c.col.saturating_add(c.width.max(1)))?;
        let is_word = |c: &Cell| c.col >= gutter && !c.text.chars().all(char::is_whitespace);
        if !is_word(&cells[idx]) {
            return None;
        }
        let mut lo = idx;
        while lo > 0 && is_word(&cells[lo - 1]) {
            lo -= 1;
        }
        let mut hi = idx;
        while hi + 1 < cells.len() && is_word(&cells[hi + 1]) {
            hi += 1;
        }
        Some((
            SelPoint {
                row,
                col: cells[lo].col,
            },
            SelPoint {
                row,
                col: cells[hi].col,
            },
        ))
    }

    /// The whole logical line containing `row` (its Hard row plus following Soft rows).
    pub fn line_at(&self, row: usize) -> Option<(SelPoint, SelPoint)> {
        if row >= self.rows.len() || self.meta[row].decor {
            return None;
        }
        let mut first = row;
        while first > 0 && self.meta[first].join == RowJoin::Soft {
            first -= 1;
        }
        let mut last = row;
        while last + 1 < self.rows.len() && self.meta[last + 1].join == RowJoin::Soft {
            last += 1;
        }
        Some((
            SelPoint {
                row: first,
                col: self.meta[first].gutter,
            },
            SelPoint {
                row: last,
                col: u16::MAX,
            },
        ))
    }
}

/// Orders two points in reading order and applies the gutter rules: a start inside a gutter
/// moves to the row's first content cell; an end inside a gutter becomes the end of the
/// previous row. Returns `None` when nothing is selected.
pub fn normalize(meta: &[RowMeta], a: SelPoint, b: SelPoint) -> Option<(SelPoint, SelPoint)> {
    let (mut start, mut end) = if a <= b { (a, b) } else { (b, a) };
    if start.row >= meta.len() {
        return None;
    }
    end.row = end.row.min(meta.len() - 1);
    let sg = meta[start.row].gutter;
    if start.col < sg {
        start.col = sg;
    }
    if end.col < meta[end.row].gutter {
        if end.row == 0 {
            return None;
        }
        end = SelPoint {
            row: end.row - 1,
            col: u16::MAX,
        };
    }
    (start <= end).then_some((start, end))
}

/// Assembles the selected source text without the final whitespace trim.
pub fn assemble(rows: &[Line<'_>], meta: &[RowMeta], a: SelPoint, b: SelPoint) -> String {
    let Some((start, end)) = normalize(meta, a, b) else {
        return String::new();
    };
    let mut out = String::new();
    let mut emitted_any = false;
    for r in start.row..=end.row {
        let m = &meta[r];
        if m.decor {
            continue;
        }
        let c_r = m.gutter;
        let lo = if r == start.row { start.col } else { c_r };
        let hi = if r == end.row { end.col } else { u16::MAX };
        let first_cell_selected = SelPoint { row: r, col: c_r } >= start && hi >= c_r;
        match m.join {
            RowJoin::Hard => {
                if emitted_any {
                    out.push('\n');
                }
                if first_cell_selected && lo <= c_r {
                    out.push_str(&m.lead);
                }
            }
            RowJoin::Soft => {
                if start.row < r && hi >= c_r {
                    out.push_str(&m.sep);
                }
            }
        }
        emitted_any = true;
        for cell in row_cells(&rows[r]) {
            if cell.col >= c_r && cell.col >= lo && cell.col <= hi {
                out.push_str(&cell.text);
            }
        }
    }
    out
}

/// Trims trailing whitespace from each line, then trailing newlines.
pub fn finish_text(raw: &str) -> String {
    let joined: Vec<&str> = raw.split('\n').map(str::trim_end).collect();
    let mut s = joined.join("\n");
    while s.ends_with('\n') {
        s.pop();
    }
    s
}

/// The text a selection from `a` to `b` copies (empty when nothing would be copied).
pub fn selection_text(rows: &[Line<'_>], meta: &[RowMeta], a: SelPoint, b: SelPoint) -> String {
    finish_text(&assemble(rows, meta, a, b))
}

/// Stable fingerprint of a selection's text.
pub fn fingerprint(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Checks `sel` against the current frame: same view epoch, pane present at the same text
/// width, both anchors resolving to unchanged blocks, and (once done) unchanged text. Returns
/// the pane's hit and the resolved endpoints.
pub fn validate<'h>(
    sel: &TextSelection,
    hits: &'h [SelectableHit],
    epoch: u64,
) -> Option<(&'h SelectableHit, SelPoint, SelPoint)> {
    if sel.epoch != epoch {
        return None;
    }
    let hit = hits.iter().find(|h| h.pane == sel.pane)?;
    if hit.text_rect.width != sel.text_width {
        return None;
    }
    let a = hit.resolve(&sel.anchor)?;
    let b = hit.resolve(&sel.head)?;
    if let SelPhase::Done { fingerprint: fp } = sel.phase
        && fingerprint(&selection_text(&hit.rows, &hit.meta, a, b)) != fp
    {
        return None;
    }
    Some((hit, a, b))
}

/// Per-row selected column ranges `(row, first_col, last_col)` for highlighting rows in
/// `visible`. Gutter cells, decor rows and cells past the row's text are never highlighted.
pub fn highlight_ranges(
    rows: &[Line<'_>],
    meta: &[RowMeta],
    a: SelPoint,
    b: SelPoint,
    visible: std::ops::Range<usize>,
) -> Vec<(usize, u16, u16)> {
    let Some((start, end)) = normalize(meta, a, b) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for r in start.row.max(visible.start)..=end.row.min(visible.end.saturating_sub(1)) {
        if r >= rows.len() || meta[r].decor {
            continue;
        }
        let w = row_width(&rows[r]);
        if w == 0 {
            continue;
        }
        let lo = if r == start.row {
            start.col
        } else {
            meta[r].gutter
        }
        .max(meta[r].gutter);
        let hi = if r == end.row { end.col } else { u16::MAX };
        // Extend the end over the whole last grapheme (wide chars span two cells).
        let mut last = None;
        for c in row_cells(&rows[r]) {
            if c.col >= lo && c.col <= hi && c.width > 0 {
                last = Some(c.col + c.width - 1);
            }
        }
        if let Some(last) = last
            && lo <= last
        {
            out.push((r, lo, last.min(w - 1)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(texts: &[&str]) -> Vec<Line<'static>> {
        texts.iter().map(|t| Line::from(t.to_string())).collect()
    }

    fn p(row: usize, col: u16) -> SelPoint {
        SelPoint { row, col }
    }

    #[test]
    fn hard_rows_join_with_newlines_and_gutters_are_skipped() {
        let r = rows(&["12:00 alice", "  hello", "  world"]);
        let m = vec![RowMeta::hard(0), RowMeta::hard(2), RowMeta::hard(2)];
        assert_eq!(
            selection_text(&r, &m, p(0, 0), p(2, 6)),
            "12:00 alice\nhello\nworld"
        );
        // A start inside the gutter clamps to the first content cell.
        assert_eq!(selection_text(&r, &m, p(1, 0), p(1, 4)), "hel");
        // An end inside a gutter ends at the end of the previous row.
        assert_eq!(selection_text(&r, &m, p(1, 2), p(2, 1)), "hello");
        // Reverse drags normalise identically.
        assert_eq!(
            selection_text(&r, &m, p(2, 6), p(0, 0)),
            selection_text(&r, &m, p(0, 0), p(2, 6))
        );
    }

    #[test]
    fn soft_rows_rejoin_through_sep() {
        let r = rows(&["  a", "  b"]);
        let m = vec![RowMeta::hard(2), RowMeta::soft(2, "    ")];
        assert_eq!(selection_text(&r, &m, p(0, 0), p(1, 9)), "a    b");
        // Starting at `b` never includes the break whitespace.
        assert_eq!(selection_text(&r, &m, p(1, 2), p(1, 9)), "b");
        // Ending in the continuation's gutter stops after `a`.
        assert_eq!(selection_text(&r, &m, p(0, 2), p(1, 1)), "a");
    }

    #[test]
    fn decor_rows_are_never_copied() {
        let r = rows(&["meta", "────", "event"]);
        let m = vec![RowMeta::hard(0), RowMeta::decor(), RowMeta::hard(0)];
        assert_eq!(selection_text(&r, &m, p(0, 0), p(2, 9)), "meta\nevent");
    }

    #[test]
    fn anchors_resolve_by_block_and_hash() {
        let mut meta = vec![RowMeta::hard(0), RowMeta::hard(0), RowMeta::hard(0)];
        set_block(&mut meta[..1], BlockKey::Msg(1).id());
        set_block(&mut meta[1..], BlockKey::Msg(2).id());
        number_blocks(&mut meta);
        let hit = SelectableHit {
            pane: SelectPane::FeedView(FeedViewKind::Channel("general".into())),
            pane_rect: Rect::new(0, 0, 10, 3),
            text_rect: Rect::new(0, 0, 10, 3),
            scroll_top: 0,
            max_scroll: 0,
            rows: rows(&["one", "two", "three"]),
            meta: meta.clone(),
        };
        let a = hit.anchor_at(2, 1).unwrap();
        assert_eq!(a.row_in_block, 1);
        assert_eq!(hit.resolve(&a), Some(p(2, 1)));

        // Evicting the first block shifts rows but keeps the anchor.
        let mut shifted = hit.clone();
        shifted.rows.remove(0);
        shifted.meta.remove(0);
        assert_eq!(shifted.resolve(&a), Some(p(1, 1)));

        // Rewriting the block's text invalidates it.
        let mut rewritten = hit.clone();
        rewritten.rows[2] = Line::from("THREE");
        assert_eq!(rewritten.resolve(&a), None);
    }

    #[test]
    fn word_and_line_helpers() {
        let mut meta = vec![RowMeta::hard(2), RowMeta::soft(2, " ")];
        set_block(&mut meta, BlockKey::Whole.id());
        number_blocks(&mut meta);
        let hit = SelectableHit {
            pane: SelectPane::FeedView(FeedViewKind::Channel("general".into())),
            pane_rect: Rect::new(0, 0, 10, 2),
            text_rect: Rect::new(0, 0, 10, 2),
            scroll_top: 0,
            max_scroll: 0,
            rows: rows(&["  foo bar", "  baz"]),
            meta,
        };
        let (s, e) = hit.word_at(0, 7).unwrap();
        assert_eq!(selection_text(&hit.rows, &hit.meta, s, e), "bar");
        assert!(hit.word_at(0, 5).is_none(), "whitespace is not a word");
        let (s, e) = hit.line_at(1).unwrap();
        assert_eq!(selection_text(&hit.rows, &hit.meta, s, e), "foo bar baz");
    }

    #[test]
    fn wide_graphemes_snap_to_their_start_cell() {
        let line = Line::from("a漢b");
        assert_eq!(snap_col(&line, 2), 1);
        assert_eq!(snap_col(&line, 1), 1);
        assert_eq!(snap_col(&line, 3), 3);
        let r = vec![line];
        let m = vec![RowMeta::hard(0)];
        assert_eq!(selection_text(&r, &m, p(0, 2), p(0, 2)), "");
        assert_eq!(selection_text(&r, &m, p(0, 1), p(0, 1)), "漢");
        let hl = highlight_ranges(&r, &m, p(0, 1), p(0, 1), 0..1);
        assert_eq!(hl, vec![(0, 1, 2)]);
    }
}
