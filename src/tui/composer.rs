//! Self-contained multi-line chat composer with word-boundary soft wrapping,
//! visual-line Up/Down navigation, word movement, click-to-position cursor,
//! and native zero-reflow terminal cursor coordinates.

use std::fmt;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};

use super::attachments::{MAX_DRAFT_ATTACHMENT_BYTES, MAX_PENDING_ATTACHMENTS};

/// An image staged in memory until the draft is successfully sent (never on disk before Send).
#[derive(Clone, PartialEq, Eq)]
pub struct PendingAttachment {
    pub display_name: String,
    pub ext: &'static str,
    pub bytes: Vec<u8>,
}

impl fmt::Debug for PendingAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingAttachment")
            .field("display_name", &self.display_name)
            .field("ext", &self.ext)
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// Snapshot of the composer submitted on Enter. The composer itself is only cleared once the
/// send succeeds.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DirectorDraft {
    /// Trimmed text (may be empty for image-only sends).
    pub text: String,
    pub attachments: Vec<PendingAttachment>,
}

/// One visual row after word-boundary soft wrapping and explicit `\n` breaks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualLine {
    /// Start char index in the underlying buffer (inclusive).
    pub char_start: usize,
    /// End char index in the underlying buffer (exclusive; excludes trailing `\n` or wrapped space).
    pub char_end: usize,
    /// Exact text rendered on this visual line.
    pub text: String,
    /// True when this is the first visual line of the buffer (rendered with `> `).
    pub is_first: bool,
}

/// Rendered geometry of the composer from the last frame, enabling click-to-place cursor
/// and visual-line `Up`/`Down` navigation at the exact active wrap width.
#[derive(Debug, Clone, Default)]
pub struct ComposerGeometry {
    pub inner_rect: Rect,
    pub text_width: usize,
    pub prefix_width: u16,
    pub scroll_y: u16,
    pub visual_lines: Vec<VisualLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerEvent {
    None,
    Submit(DirectorDraft),
    Cancel,
}

#[derive(Debug, Clone, Default)]
pub struct Composer {
    text: String,
    /// Cursor position as a character index (`0..=text.chars().count()`).
    cursor: usize,
    /// Sticky visual column preserved across consecutive `Up`/`Down` presses.
    preferred_col: Option<usize>,
    /// Pending image attachments shown on the strip row below the text.
    attachments: Vec<PendingAttachment>,
    /// Sequence for clipboard image names (`image-1.png`, `image-2.png`, …).
    next_image_seq: usize,
}

impl Composer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Resets text, cursor, and attachments. Only called after a successful send.
    pub fn clear(&mut self) {
        self.clear_text();
        self.attachments.clear();
        self.next_image_seq = 0;
    }

    /// Clears text and cursor only, keeping pending attachments (`Ctrl+U`).
    pub fn clear_text(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.preferred_col = None;
    }

    pub fn attachments(&self) -> &[PendingAttachment] {
        &self.attachments
    }

    pub fn has_attachments(&self) -> bool {
        !self.attachments.is_empty()
    }

    /// True when there is text or at least one pending attachment.
    pub fn has_draft(&self) -> bool {
        !self.text.is_empty() || self.has_attachments()
    }

    /// Adds a pending attachment, enforcing the per-draft count and total-size caps.
    pub fn add_attachment(&mut self, att: PendingAttachment) -> Result<(), String> {
        if self.attachments.len() >= MAX_PENDING_ATTACHMENTS {
            return Err(format!("Max {MAX_PENDING_ATTACHMENTS} images per message"));
        }
        let total: usize = self.attachments.iter().map(|a| a.bytes.len()).sum();
        if total.saturating_add(att.bytes.len()) > MAX_DRAFT_ATTACHMENT_BYTES {
            return Err(format!(
                "Draft image total exceeds {} MiB",
                MAX_DRAFT_ATTACHMENT_BYTES / (1024 * 1024)
            ));
        }
        self.attachments.push(att);
        Ok(())
    }

    pub fn remove_attachment(&mut self, idx: usize) -> Option<PendingAttachment> {
        (idx < self.attachments.len()).then(|| self.attachments.remove(idx))
    }

    /// Returns the next clipboard image name (`image-1.png`, `image-2.png`, …).
    pub fn next_clipboard_name(&mut self, ext: &str) -> String {
        self.next_image_seq += 1;
        format!("image-{}.{ext}", self.next_image_seq)
    }

    pub fn insert_str(&mut self, s: &str) {
        // Normalize CRLF/CR pastes to LF.
        let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
        let byte_idx = char_to_byte_idx(&self.text, self.cursor);
        self.text.insert_str(byte_idx, &normalized);
        self.cursor += normalized.chars().count();
        self.preferred_col = None;
    }

    pub fn insert_char(&mut self, ch: char) {
        let byte_idx = char_to_byte_idx(&self.text, self.cursor);
        self.text.insert(byte_idx, ch);
        self.cursor += 1;
        self.preferred_col = None;
    }

    /// Computes word-boundary soft-wrapped visual lines for the current buffer at `max_w`.
    ///
    /// - Explicit `\n` always starts a new visual line.
    /// - Lines longer than `max_w` wrap cleanly at whitespace boundaries; only single words
    ///   longer than `max_w` are hard-broken across rows.
    /// - Never injects a cursor character into text, so cursor movement never shifts or reflows text.
    pub fn wrap_lines(&self, max_w: usize) -> Vec<VisualLine> {
        let max_w = max_w.max(1);
        let chars: Vec<char> = self.text.chars().collect();
        let n = chars.len();
        let mut out: Vec<VisualLine> = Vec::new();
        let mut i = 0usize;

        loop {
            let line_start = i;
            // Scan up to the next explicit newline (paragraph boundary).
            let mut para_end = i;
            while para_end < n && chars[para_end] != '\n' {
                para_end += 1;
            }

            if line_start == para_end {
                out.push(VisualLine {
                    char_start: line_start,
                    char_end: line_start,
                    text: String::new(),
                    is_first: out.is_empty(),
                });
            } else {
                let mut seg_start = line_start;
                while seg_start < para_end {
                    let remaining = para_end - seg_start;
                    if remaining <= max_w {
                        let text: String = chars[seg_start..para_end].iter().collect();
                        out.push(VisualLine {
                            char_start: seg_start,
                            char_end: para_end,
                            text,
                            is_first: out.is_empty(),
                        });
                        seg_start = para_end;
                    } else {
                        // Look backward from `seg_start + max_w` for the last whitespace break.
                        let limit = seg_start + max_w;
                        let mut break_space: Option<usize> = None;
                        for idx in (seg_start..=limit).rev() {
                            if idx < para_end && chars[idx].is_whitespace() {
                                break_space = Some(idx);
                                break;
                            }
                        }

                        if let Some(sp) = break_space
                            && sp > seg_start
                        {
                            // Keep text up to the space; consume the single wrapping space so the
                            // next visual line starts flush on the next word.
                            let text: String = chars[seg_start..sp].iter().collect();
                            out.push(VisualLine {
                                char_start: seg_start,
                                char_end: sp,
                                text,
                                is_first: out.is_empty(),
                            });
                            seg_start = sp + 1;
                            // If paragraph ends right on that wrapping space, emit trailing empty row
                            // so cursor after trailing space lands naturally on the next row.
                            if seg_start == para_end {
                                out.push(VisualLine {
                                    char_start: para_end,
                                    char_end: para_end,
                                    text: String::new(),
                                    is_first: out.is_empty(),
                                });
                            }
                        } else {
                            // Single word longer than `max_w`: hard-break at `max_w`.
                            let text: String = chars[seg_start..limit].iter().collect();
                            out.push(VisualLine {
                                char_start: seg_start,
                                char_end: limit,
                                text,
                                is_first: out.is_empty(),
                            });
                            seg_start = limit;
                        }
                    }
                }
            }

            if para_end < n && chars[para_end] == '\n' {
                i = para_end + 1;
                if i == n {
                    // Trailing newline creates an empty final visual line for the cursor.
                    out.push(VisualLine {
                        char_start: n,
                        char_end: n,
                        text: String::new(),
                        is_first: out.is_empty(),
                    });
                    break;
                }
            } else {
                break;
            }
        }

        if out.is_empty() {
            out.push(VisualLine {
                char_start: 0,
                char_end: 0,
                text: String::new(),
                is_first: true,
            });
        }
        out
    }

    /// Returns `(visual_row, visual_col)` for the current cursor against `lines`.
    pub fn cursor_visual_pos(&self, lines: &[VisualLine]) -> (usize, usize) {
        if lines.is_empty() {
            return (0, 0);
        }
        let c = self.cursor;
        for (row, line) in lines.iter().enumerate() {
            if c >= line.char_start && c <= line.char_end {
                // If cursor sits right at a soft-wrap boundary where the next line begins at `c`
                // (hard-wrapped word without consumed space), prefer the start of the next line
                // only when `c == next.char_start` and we are strictly past the line width.
                return (row, c - line.char_start);
            }
            // If `c` is the consumed wrapping space right after `line.char_end`, place cursor at
            // the end of this visual line (or start of next if at `next.char_start`).
            if let Some(next) = lines.get(row + 1)
                && c > line.char_end
                && c < next.char_start
            {
                return (row, line.char_end - line.char_start);
            }
        }
        let last_row = lines.len() - 1;
        let last = &lines[last_row];
        (last_row, last.char_end.saturating_sub(last.char_start))
    }

    /// Maps a screen click `(column, row)` inside `geom` to the exact buffer char offset.
    pub fn set_cursor_from_click(&mut self, pos: Position, geom: &ComposerGeometry) {
        if geom.visual_lines.is_empty() {
            self.cursor = 0;
            self.preferred_col = None;
            return;
        }
        let rel_y = pos.y.saturating_sub(geom.inner_rect.y) as usize;
        let line_idx = (geom.scroll_y as usize + rel_y).min(geom.visual_lines.len() - 1);
        let line = &geom.visual_lines[line_idx];
        let text_start_x = geom.inner_rect.x.saturating_add(geom.prefix_width);
        let col = pos.x.saturating_sub(text_start_x) as usize;
        let line_len = line.char_end.saturating_sub(line.char_start);
        self.cursor = line.char_start + col.min(line_len);
        self.preferred_col = None;
    }

    pub fn handle_key(&mut self, key: KeyEvent, wrap_width: usize) -> ComposerEvent {
        let len = self.text.chars().count();
        self.cursor = self.cursor.min(len);

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('u') | KeyCode::Char('U') => {
                    self.clear_text();
                    return ComposerEvent::None;
                }
                KeyCode::Char('a') | KeyCode::Char('A') => {
                    self.cursor = 0;
                    self.preferred_col = None;
                    return ComposerEvent::None;
                }
                KeyCode::Char('e') | KeyCode::Char('E') => {
                    self.cursor = len;
                    self.preferred_col = None;
                    return ComposerEvent::None;
                }
                KeyCode::Char('w') | KeyCode::Char('W') => {
                    self.delete_prev_word();
                    return ComposerEvent::None;
                }
                KeyCode::Char('j') | KeyCode::Char('J') => {
                    self.insert_char('\n');
                    return ComposerEvent::None;
                }
                KeyCode::Left => {
                    self.move_word_left();
                    return ComposerEvent::None;
                }
                KeyCode::Right => {
                    self.move_word_right();
                    return ComposerEvent::None;
                }
                _ => return ComposerEvent::None,
            }
        }

        if key.modifiers.contains(KeyModifiers::ALT) {
            match key.code {
                KeyCode::Enter => {
                    self.insert_char('\n');
                    return ComposerEvent::None;
                }
                KeyCode::Left | KeyCode::Char('b') | KeyCode::Char('B') => {
                    self.move_word_left();
                    return ComposerEvent::None;
                }
                KeyCode::Right | KeyCode::Char('f') | KeyCode::Char('F') => {
                    self.move_word_right();
                    return ComposerEvent::None;
                }
                KeyCode::Backspace => {
                    self.delete_prev_word();
                    return ComposerEvent::None;
                }
                _ => return ComposerEvent::None,
            }
        }

        if key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT) {
            self.insert_char('\n');
            return ComposerEvent::None;
        }

        match key.code {
            KeyCode::Esc => ComposerEvent::Cancel,
            KeyCode::Enter => {
                let submitted = self.text.trim().to_string();
                if submitted.is_empty() && self.attachments.is_empty() {
                    ComposerEvent::Cancel
                } else {
                    // Snapshot only: the composer is cleared by the app after a successful send.
                    ComposerEvent::Submit(DirectorDraft {
                        text: submitted,
                        attachments: self.attachments.clone(),
                    })
                }
            }
            KeyCode::Backspace => {
                if self.text.is_empty() {
                    self.attachments.pop();
                } else if self.cursor > 0 {
                    let b0 = char_to_byte_idx(&self.text, self.cursor - 1);
                    let b1 = char_to_byte_idx(&self.text, self.cursor);
                    self.text.replace_range(b0..b1, "");
                    self.cursor -= 1;
                    self.preferred_col = None;
                }
                ComposerEvent::None
            }
            KeyCode::Delete => {
                if self.cursor < len {
                    let b0 = char_to_byte_idx(&self.text, self.cursor);
                    let b1 = char_to_byte_idx(&self.text, self.cursor + 1);
                    self.text.replace_range(b0..b1, "");
                    self.preferred_col = None;
                }
                ComposerEvent::None
            }
            KeyCode::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                self.preferred_col = None;
                ComposerEvent::None
            }
            KeyCode::Right => {
                self.cursor = (self.cursor + 1).min(len);
                self.preferred_col = None;
                ComposerEvent::None
            }
            KeyCode::Up => {
                self.move_vertical(-1, wrap_width);
                ComposerEvent::None
            }
            KeyCode::Down => {
                self.move_vertical(1, wrap_width);
                ComposerEvent::None
            }
            KeyCode::Home => {
                let lines = self.wrap_lines(wrap_width);
                let (row, _) = self.cursor_visual_pos(&lines);
                self.cursor = lines[row].char_start;
                self.preferred_col = None;
                ComposerEvent::None
            }
            KeyCode::End => {
                let lines = self.wrap_lines(wrap_width);
                let (row, _) = self.cursor_visual_pos(&lines);
                self.cursor = lines[row].char_end;
                self.preferred_col = None;
                ComposerEvent::None
            }
            KeyCode::Char(ch) => {
                self.insert_char(ch);
                ComposerEvent::None
            }
            _ => ComposerEvent::None,
        }
    }

    fn move_vertical(&mut self, delta: isize, wrap_width: usize) {
        let lines = self.wrap_lines(wrap_width);
        let (row, col) = self.cursor_visual_pos(&lines);
        let target_col = self.preferred_col.unwrap_or(col);

        let next_row = if delta < 0 {
            if row == 0 {
                return;
            }
            row - 1
        } else {
            if row + 1 >= lines.len() {
                return;
            }
            row + 1
        };

        let target = &lines[next_row];
        let target_len = target.char_end.saturating_sub(target.char_start);
        self.cursor = target.char_start + target_col.min(target_len);
        self.preferred_col = Some(target_col);
    }

    fn move_word_left(&mut self) {
        let chars: Vec<char> = self.text.chars().collect();
        let mut idx = self.cursor.min(chars.len());
        while idx > 0 && chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        while idx > 0 && !chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        self.cursor = idx;
        self.preferred_col = None;
    }

    fn move_word_right(&mut self) {
        let chars: Vec<char> = self.text.chars().collect();
        let n = chars.len();
        let mut idx = self.cursor.min(n);
        while idx < n && !chars[idx].is_whitespace() {
            idx += 1;
        }
        while idx < n && chars[idx].is_whitespace() {
            idx += 1;
        }
        self.cursor = idx;
        self.preferred_col = None;
    }

    fn delete_prev_word(&mut self) {
        let prev_cursor = self.cursor;
        self.move_word_left();
        if self.cursor < prev_cursor {
            let b0 = char_to_byte_idx(&self.text, self.cursor);
            let b1 = char_to_byte_idx(&self.text, prev_cursor);
            self.text.replace_range(b0..b1, "");
        }
        self.preferred_col = None;
    }
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyEventKind, KeyEventState};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    #[test]
    fn word_wrapping_does_not_split_words_and_supports_up_down_and_click() {
        let mut c = Composer::new();
        c.insert_str("This is a test of text input just to see if the wrapping is working the way that I would expect it to.");

        // Width 60 should wrap cleanly between "is" and "working", never "worki" / "ng".
        let lines = c.wrap_lines(60);
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0].text,
            "This is a test of text input just to see if the wrapping is"
        );
        assert_eq!(lines[1].text, "working the way that I would expect it to.");

        // Cursor starts at end of line 1; pressing Up moves to line 0 preserving column.
        let (r0, col0) = c.cursor_visual_pos(&lines);
        assert_eq!(r0, 1);
        assert_eq!(col0, lines[1].text.len());

        c.handle_key(key(KeyCode::Up), 60);
        let (r1, col1) = c.cursor_visual_pos(&lines);
        assert_eq!(r1, 0);
        assert_eq!(col1, col0);

        // Moving cursor left/right NEVER changes wrapped line text.
        c.handle_key(key(KeyCode::Left), 60);
        assert_eq!(c.wrap_lines(60), lines);

        // Clicking line 1, col 8 ("the") lands cursor right on 't'.
        let geom = ComposerGeometry {
            inner_rect: Rect::new(10, 20, 62, 4),
            text_width: 60,
            prefix_width: 2,
            scroll_y: 0,
            visual_lines: lines.clone(),
        };
        c.set_cursor_from_click(Position::new(10 + 2 + 8, 21), &geom);
        let (rc, cc) = c.cursor_visual_pos(&lines);
        assert_eq!((rc, cc), (1, 8));
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent {
            code: KeyCode::Char(c),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn img(name: &str, len: usize) -> PendingAttachment {
        PendingAttachment {
            display_name: name.to_string(),
            ext: "png",
            bytes: vec![0u8; len],
        }
    }

    #[test]
    fn attachments_add_remove_and_draft_state() {
        let mut c = Composer::new();
        assert!(!c.has_draft());
        assert_eq!(c.next_clipboard_name("png"), "image-1.png");
        assert_eq!(c.next_clipboard_name("jpg"), "image-2.jpg");
        c.add_attachment(img("a.png", 10)).unwrap();
        assert!(c.has_attachments());
        assert!(c.has_draft());
        assert!(c.is_empty(), "text stays empty");
        c.add_attachment(img("b.png", 10)).unwrap();
        assert_eq!(c.remove_attachment(0).unwrap().display_name, "a.png");
        assert!(c.remove_attachment(5).is_none());
        assert_eq!(c.attachments().len(), 1);
        c.clear();
        assert!(!c.has_draft());
        assert_eq!(c.next_clipboard_name("png"), "image-1.png");
    }

    #[test]
    fn attachment_count_and_total_caps() {
        let mut c = Composer::new();
        for i in 0..MAX_PENDING_ATTACHMENTS {
            c.add_attachment(img(&format!("{i}.png"), 1)).unwrap();
        }
        let err = c.add_attachment(img("x.png", 1)).unwrap_err();
        assert_eq!(err, "Max 8 images per message");

        let mut c = Composer::new();
        c.add_attachment(img("big.png", MAX_DRAFT_ATTACHMENT_BYTES - 5))
            .unwrap();
        let err = c.add_attachment(img("more.png", 6)).unwrap_err();
        assert_eq!(err, "Draft image total exceeds 32 MiB");
        c.add_attachment(img("fits.png", 5)).unwrap();
    }

    #[test]
    fn enter_snapshots_without_clearing_and_supports_image_only() {
        let mut c = Composer::new();
        assert_eq!(c.handle_key(key(KeyCode::Enter), 60), ComposerEvent::Cancel);

        c.insert_str("  hi  ");
        c.add_attachment(img("a.png", 3)).unwrap();
        let ComposerEvent::Submit(draft) = c.handle_key(key(KeyCode::Enter), 60) else {
            panic!("expected submit");
        };
        assert_eq!(draft.text, "hi");
        assert_eq!(draft.attachments, vec![img("a.png", 3)]);
        assert_eq!(c.text(), "  hi  ", "Enter must not clear the composer");
        assert_eq!(c.attachments().len(), 1);

        let mut c = Composer::new();
        c.add_attachment(img("only.png", 3)).unwrap();
        let ComposerEvent::Submit(draft) = c.handle_key(key(KeyCode::Enter), 60) else {
            panic!("expected image-only submit");
        };
        assert!(draft.text.is_empty());
        assert_eq!(draft.attachments.len(), 1);
    }

    #[test]
    fn backspace_and_ctrl_u_with_attachments() {
        let mut c = Composer::new();
        c.add_attachment(img("a.png", 1)).unwrap();
        c.add_attachment(img("b.png", 1)).unwrap();
        c.insert_str("ab");
        c.handle_key(key(KeyCode::Backspace), 60);
        assert_eq!(c.text(), "a");
        assert_eq!(
            c.attachments().len(),
            2,
            "backspace with text deletes a char"
        );

        c.handle_key(ctrl('u'), 60);
        assert_eq!(c.text(), "");
        assert_eq!(c.attachments().len(), 2, "Ctrl+U keeps attachments");

        c.handle_key(key(KeyCode::Backspace), 60);
        assert_eq!(c.attachments().len(), 1);
        assert_eq!(c.attachments()[0].display_name, "a.png");
        c.handle_key(key(KeyCode::Backspace), 60);
        assert!(!c.has_draft());
        c.handle_key(key(KeyCode::Backspace), 60);
        assert!(!c.has_draft());
    }

    fn key_mod(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn shift_enter() -> KeyEvent {
        key_mod(KeyCode::Enter, KeyModifiers::SHIFT)
    }

    #[test]
    fn shift_enter_inserts_newline_mid_line_without_submitting() {
        let mut c = Composer::new();
        c.insert_str("abcd");
        c.handle_key(key(KeyCode::Left), 60);
        c.handle_key(key(KeyCode::Left), 60);
        assert_eq!(c.cursor(), 2);
        assert_eq!(c.handle_key(shift_enter(), 60), ComposerEvent::None);
        assert_eq!(c.text(), "ab\ncd");
        assert_eq!(c.cursor(), 3);
        let lines = c.wrap_lines(60);
        assert_eq!(lines.len(), 2, "composer grows by a line");
        assert_eq!(
            c.cursor_visual_pos(&lines),
            (1, 0),
            "cursor on the new line"
        );
    }

    #[test]
    fn shift_enter_with_lock_state_bits_still_inserts_newline() {
        // Kitty `CSI 13;194u`: SHIFT plus Caps Lock and Num Lock, which crossterm reports in
        // `state` rather than `modifiers`.
        let mut c = Composer::new();
        c.insert_str("ab");
        let mut k = shift_enter();
        k.state = KeyEventState::CAPS_LOCK | KeyEventState::NUM_LOCK;
        assert_eq!(c.handle_key(k, 60), ComposerEvent::None);
        assert_eq!(c.text(), "ab\n");
    }

    #[test]
    fn multiline_draft_submits_on_plain_enter_with_trailing_newline_trimmed() {
        let mut c = Composer::new();
        for k in [
            key(KeyCode::Char('a')),
            shift_enter(),
            key(KeyCode::Char('b')),
            shift_enter(),
            key(KeyCode::Char('c')),
            shift_enter(),
        ] {
            assert_eq!(c.handle_key(k, 60), ComposerEvent::None);
        }
        let ComposerEvent::Submit(draft) = c.handle_key(key(KeyCode::Enter), 60) else {
            panic!("plain Enter must submit");
        };
        assert_eq!(draft.text, "a\nb\nc");
    }

    #[test]
    fn alt_enter_and_ctrl_j_fallbacks_still_insert_newlines() {
        let mut c = Composer::new();
        for k in [
            key_mod(KeyCode::Enter, KeyModifiers::ALT),
            ctrl('j'),
            ctrl('J'),
            key_mod(
                KeyCode::Char('j'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
        ] {
            assert_eq!(c.handle_key(k, 60), ComposerEvent::None);
        }
        assert_eq!(c.text(), "\n\n\n\n");
    }

    #[test]
    fn kitty_shaped_events_keep_existing_bindings() {
        let mut c = Composer::new();
        // Shifted printable: uppercase char with SHIFT inserts the char.
        c.handle_key(key_mod(KeyCode::Char('A'), KeyModifiers::SHIFT), 60);
        assert_eq!(c.text(), "A");
        // Ctrl+Shift+U arrives as lowercase `u` with CONTROL|SHIFT and still clears.
        c.handle_key(
            key_mod(
                KeyCode::Char('u'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            60,
        );
        assert_eq!(c.text(), "");
        // Ctrl+Shift+Enter stays a no-op (neither newline nor send).
        c.insert_str("x");
        assert_eq!(
            c.handle_key(
                key_mod(KeyCode::Enter, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
                60
            ),
            ComposerEvent::None
        );
        assert_eq!(c.text(), "x");
        // Esc (`CSI 27u`) cancels; plain Enter submits.
        assert_eq!(c.handle_key(key(KeyCode::Esc), 60), ComposerEvent::Cancel);
        assert!(matches!(
            c.handle_key(key(KeyCode::Enter), 60),
            ComposerEvent::Submit(d) if d.text == "x"
        ));
    }
}
