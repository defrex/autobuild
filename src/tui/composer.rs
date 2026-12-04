//! Self-contained multi-line chat composer with word-boundary soft wrapping,
//! visual-line Up/Down navigation, word movement, click-to-position cursor,
//! and native zero-reflow terminal cursor coordinates.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};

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
    Submit(String),
    Cancel,
}

#[derive(Debug, Clone, Default)]
pub struct Composer {
    text: String,
    /// Cursor position as a character index (`0..=text.chars().count()`).
    cursor: usize,
    /// Sticky visual column preserved across consecutive `Up`/`Down` presses.
    preferred_col: Option<usize>,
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

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.preferred_col = None;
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
                    self.clear();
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
                if submitted.is_empty() {
                    ComposerEvent::Cancel
                } else {
                    self.clear();
                    ComposerEvent::Submit(submitted)
                }
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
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
}
