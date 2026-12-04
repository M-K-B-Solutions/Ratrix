//! Pure UTF-8 / UTF-16 / grapheme-cluster text editing buffer.
//!
//! Decoupled from GPUI rendering so cursor movement, word deletion, IME UTF-16
//! range translation, and masked password projection are thoroughly unit-tested.

use std::{fmt, ops::Range};

use unicode_segmentation::UnicodeSegmentation;

const MASK_CHAR: &str = "•";

/// Pure editing state backing [`crate::components::text_input::MonoTextInput`].
#[derive(Clone, PartialEq, Eq)]
pub struct TextBuffer {
    content: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    masked: bool,
}

impl fmt::Debug for TextBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let content_dbg = if self.masked {
            "[REDACTED]"
        } else {
            self.content.as_str()
        };
        f.debug_struct("TextBuffer")
            .field("content", &content_dbg)
            .field("selected_range", &self.selected_range)
            .field("selection_reversed", &self.selection_reversed)
            .field("marked_range", &self.marked_range)
            .field("masked", &self.masked)
            .finish()
    }
}

impl TextBuffer {
    /// Creates an empty [`TextBuffer`].
    pub fn new(masked: bool) -> Self {
        Self {
            content: String::new(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            masked,
        }
    }

    /// Creates a [`TextBuffer`] initialized with `text` and the caret at the end.
    pub fn with_text(text: impl Into<String>, masked: bool) -> Self {
        let content: String = text.into();
        let len = content.len();
        Self {
            content,
            selected_range: len..len,
            selection_reversed: false,
            marked_range: None,
            masked,
        }
    }

    #[inline]
    pub fn content(&self) -> &str {
        &self.content
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    #[inline]
    pub fn is_masked(&self) -> bool {
        self.masked
    }

    #[inline]
    pub fn set_masked(&mut self, masked: bool) {
        self.masked = masked;
    }

    #[inline]
    pub fn selected_range(&self) -> Range<usize> {
        self.selected_range.clone()
    }

    #[inline]
    pub fn selection_reversed(&self) -> bool {
        self.selection_reversed
    }

    #[inline]
    pub fn marked_range(&self) -> Option<Range<usize>> {
        self.marked_range.clone()
    }

    #[inline]
    pub fn unmark(&mut self) {
        self.marked_range = None;
    }

    /// Replaces the entire buffer contents and places the caret at the end.
    pub fn set_text(&mut self, text: impl Into<String>) {
        if self.masked {
            ratrix_core::zeroize_string(&mut self.content);
        }
        self.content = text.into();
        let len = self.content.len();
        self.selected_range = len..len;
        self.selection_reversed = false;
        self.marked_range = None;
    }

    /// Clears all text, selection, and marked IME composition state (zeroizing masked buffers).
    pub fn clear(&mut self) {
        if self.masked {
            ratrix_core::zeroize_string(&mut self.content);
        } else {
            self.content.clear();
        }
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
    }

    #[inline]
    pub fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    #[inline]
    pub fn selected_text(&self) -> &str {
        &self.content[self.selected_range.clone()]
    }

    pub fn move_to(&mut self, offset: usize) {
        let clamped = self.clamp_to_char_boundary(offset);
        self.selected_range = clamped..clamped;
        self.selection_reversed = false;
    }

    pub fn select_to(&mut self, offset: usize) {
        let clamped = self.clamp_to_char_boundary(offset);
        if self.selection_reversed {
            self.selected_range.start = clamped;
        } else {
            self.selected_range.end = clamped;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
    }

    pub fn select_all(&mut self) {
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
    }

    pub fn move_left(&mut self) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            self.move_to(prev);
        } else {
            self.move_to(self.selected_range.start);
        }
    }

    pub fn move_right(&mut self) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.selected_range.end);
            self.move_to(next);
        } else {
            self.move_to(self.selected_range.end);
        }
    }

    pub fn move_word_left(&mut self) {
        let target = self.previous_word_boundary(self.cursor_offset());
        self.move_to(target);
    }

    pub fn move_word_right(&mut self) {
        let target = self.next_word_boundary(self.cursor_offset());
        self.move_to(target);
    }

    pub fn select_left(&mut self) {
        let prev = self.previous_boundary(self.cursor_offset());
        self.select_to(prev);
    }

    pub fn select_right(&mut self) {
        let next = self.next_boundary(self.cursor_offset());
        self.select_to(next);
    }

    pub fn select_home(&mut self) {
        self.select_to(0);
    }

    pub fn select_end(&mut self) {
        self.select_to(self.content.len());
    }

    pub fn delete_backward(&mut self) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            self.select_to(prev);
        }
        self.replace_range(None, "");
    }

    pub fn delete_forward(&mut self) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            self.select_to(next);
        }
        self.replace_range(None, "");
    }

    pub fn delete_word_backward(&mut self) {
        if self.selected_range.is_empty() {
            let prev = self.previous_word_boundary(self.cursor_offset());
            self.select_to(prev);
        }
        self.replace_range(None, "");
    }

    pub fn replace_range(&mut self, range_utf16: Option<Range<usize>>, new_text: &str) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        let range = self.clamp_range(range);

        let mut updated = String::with_capacity(self.content.len() - range.len() + new_text.len());
        updated.push_str(&self.content[..range.start]);
        updated.push_str(new_text);
        updated.push_str(&self.content[range.end..]);
        if self.masked {
            ratrix_core::zeroize_string(&mut self.content);
        }
        self.content = updated;

        let new_caret = range.start + new_text.len();
        self.selected_range = new_caret..new_caret;
        self.selection_reversed = false;
        self.marked_range = None;
    }

    pub fn replace_and_mark(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        let range = self.clamp_range(range);

        let mut updated = String::with_capacity(self.content.len() - range.len() + new_text.len());
        updated.push_str(&self.content[..range.start]);
        updated.push_str(new_text);
        updated.push_str(&self.content[range.end..]);
        if self.masked {
            ratrix_core::zeroize_string(&mut self.content);
        }
        self.content = updated;

        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }

        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|r| {
                let start = range.start + self.offset_from_utf16_in_slice(new_text, r.start);
                let end = range.start + self.offset_from_utf16_in_slice(new_text, r.end);
                self.clamp_range(start..end)
            })
            .unwrap_or_else(|| {
                let caret = range.start + new_text.len();
                caret..caret
            });
        self.selection_reversed = false;
    }

    pub fn text_for_utf16_range(&self, range_utf16: Range<usize>) -> (Range<usize>, String) {
        let range = self.range_from_utf16(&range_utf16);
        let actual_utf16 = self.range_to_utf16(&range);
        (actual_utf16, self.content[range].to_owned())
    }

    pub fn offset_from_utf16(&self, offset_utf16: usize) -> usize {
        self.offset_from_utf16_in_slice(&self.content, offset_utf16)
    }

    pub fn offset_to_utf16(&self, offset_utf8: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(offset_utf8);
        let mut utf16_count = 0;
        for ch in self.content[..clamped].chars() {
            utf16_count += ch.len_utf16();
        }
        utf16_count
    }

    pub fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    pub fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        let start = self.offset_from_utf16(range_utf16.start);
        let end = self.offset_from_utf16(range_utf16.end);
        if start <= end {
            start..end
        } else {
            end..start
        }
    }

    pub fn previous_boundary(&self, offset: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(offset);
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < clamped).then_some(idx))
            .unwrap_or(0)
    }

    pub fn next_boundary(&self, offset: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(offset);
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > clamped).then_some(idx))
            .unwrap_or(self.content.len())
    }

    pub fn previous_word_boundary(&self, offset: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(offset);
        let mut idx = clamped;
        let graphemes: Vec<(usize, &str)> =
            self.content[..clamped].grapheme_indices(true).collect();
        let mut i = graphemes.len();
        while i > 0 && graphemes[i - 1].1.chars().all(char::is_whitespace) {
            i -= 1;
            idx = graphemes[i].0;
        }
        while i > 0 && !graphemes[i - 1].1.chars().all(char::is_whitespace) {
            i -= 1;
            idx = graphemes[i].0;
        }
        idx
    }

    pub fn next_word_boundary(&self, offset: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(offset);
        let graphemes: Vec<(usize, &str)> =
            self.content[clamped..].grapheme_indices(true).collect();
        let mut i = 0;
        while i < graphemes.len() && graphemes[i].1.chars().all(char::is_whitespace) {
            i += 1;
        }
        while i < graphemes.len() && !graphemes[i].1.chars().all(char::is_whitespace) {
            i += 1;
        }
        if i < graphemes.len() {
            clamped + graphemes[i].0
        } else {
            self.content.len()
        }
    }

    /// Returns UTF-8 byte ranges for every `\n`-delimited logical line (always at least 1 range).
    pub fn line_ranges(&self) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        let mut start = 0usize;
        for (idx, ch) in self.content.char_indices() {
            if ch == '\n' {
                ranges.push(start..idx);
                start = idx + 1;
            }
        }
        ranges.push(start..self.content.len());
        ranges
    }

    /// Number of `\n`-delimited logical lines (minimum `1`).
    #[inline]
    pub fn line_count(&self) -> usize {
        self.content.bytes().filter(|&b| b == b'\n').count() + 1
    }

    /// Returns `(line_idx, byte_offset_within_line)` for the current caret position.
    pub fn cursor_line_and_col(&self) -> (usize, usize) {
        let caret = self.cursor_offset();
        let ranges = self.line_ranges();
        for (idx, r) in ranges.iter().enumerate() {
            if caret <= r.end {
                return (idx, caret.saturating_sub(r.start));
            }
        }
        let last_idx = ranges.len().saturating_sub(1);
        let last = &ranges[last_idx];
        (last_idx, last.len())
    }

    /// Moves the caret vertically by `delta` logical lines while preserving grapheme column count.
    /// Returns `false` without mutating state if already at the top or bottom line boundary.
    pub fn move_vertical(&mut self, delta: isize) -> bool {
        if delta == 0 {
            return false;
        }
        let ranges = self.line_ranges();
        let (cur_line, col_bytes) = self.cursor_line_and_col();
        let target_isize = cur_line as isize + delta;
        if target_isize < 0 || target_isize >= ranges.len() as isize {
            return false;
        }
        let target_line = target_isize as usize;
        let cur_slice = &self.content[ranges[cur_line].clone()];
        let clamped_col = col_bytes.min(cur_slice.len());
        let grapheme_col = cur_slice[..clamped_col].graphemes(true).count();

        let target_range = &ranges[target_line];
        let target_slice = &self.content[target_range.clone()];
        let target_offset_in_line = target_slice
            .grapheme_indices(true)
            .nth(grapheme_col)
            .map(|(idx, _)| idx)
            .unwrap_or(target_slice.len());

        self.move_to(target_range.start + target_offset_in_line);
        true
    }

    /// Returns the rendered display string (masked with `•` per grapheme when `masked == true`).
    pub fn display_text(&self) -> String {
        if !self.masked {
            return self.content.clone();
        }
        MASK_CHAR.repeat(self.content.graphemes(true).count())
    }

    /// Projects a raw UTF-8 byte offset into a UTF-8 byte offset in [`Self::display_text`].
    pub fn raw_index_to_display(&self, raw_offset: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(raw_offset);
        if !self.masked {
            return clamped;
        }
        let grapheme_count = self.content[..clamped].graphemes(true).count();
        grapheme_count * MASK_CHAR.len()
    }

    /// Projects a UTF-8 byte offset in [`Self::display_text`] back into a raw UTF-8 byte offset.
    pub fn display_index_to_raw(&self, display_offset: usize) -> usize {
        if !self.masked {
            return self.clamp_to_char_boundary(display_offset);
        }
        let target_graphemes = display_offset / MASK_CHAR.len();
        if target_graphemes == 0 {
            return 0;
        }
        self.content
            .grapheme_indices(true)
            .nth(target_graphemes)
            .map(|(idx, _)| idx)
            .unwrap_or(self.content.len())
    }

    pub fn display_selected_range(&self) -> Range<usize> {
        self.raw_index_to_display(self.selected_range.start)
            ..self.raw_index_to_display(self.selected_range.end)
    }

    pub fn display_marked_range(&self) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|r| self.raw_index_to_display(r.start)..self.raw_index_to_display(r.end))
    }

    fn offset_from_utf16_in_slice(&self, slice: &str, offset_utf16: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in slice.chars() {
            if utf16_count >= offset_utf16 {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn clamp_to_char_boundary(&self, offset: usize) -> usize {
        let mut idx = offset.min(self.content.len());
        while idx > 0 && !self.content.is_char_boundary(idx) {
            idx -= 1;
        }
        idx
    }

    fn clamp_range(&self, range: Range<usize>) -> Range<usize> {
        let a = self.clamp_to_char_boundary(range.start);
        let b = self.clamp_to_char_boundary(range.end);
        if a <= b {
            a..b
        } else {
            b..a
        }
    }
}

impl Drop for TextBuffer {
    fn drop(&mut self) {
        if self.masked {
            ratrix_core::zeroize_string(&mut self.content);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TextBuffer;

    #[test]
    fn ascii_and_multibyte_grapheme_navigation_and_deletion() {
        let mut buf = TextBuffer::new(false);
        buf.replace_range(None, "hi 🦀!");
        assert_eq!(buf.content(), "hi 🦀!");
        assert_eq!(buf.cursor_offset(), "hi 🦀!".len());

        // Move left across '!' and '🦀' (4 bytes)
        buf.move_left();
        assert_eq!(buf.cursor_offset(), "hi 🦀".len());
        buf.move_left();
        assert_eq!(buf.cursor_offset(), "hi ".len());

        // Delete forward removes the crab emoji cleanly without splitting UTF-8
        buf.delete_forward();
        assert_eq!(buf.content(), "hi !");

        // Word backward deletes "hi "
        buf.move_to(buf.content().len());
        buf.delete_word_backward();
        assert_eq!(buf.content(), "hi ");
        buf.delete_word_backward();
        assert_eq!(buf.content(), "");
    }

    #[test]
    fn utf16_ime_and_marked_composition_round_trip() {
        let mut buf = TextBuffer::with_text("a🦀b", false);
        // 'a' (1 utf16) + '🦀' (2 utf16) + 'b' (1 utf16) = 4 utf16 units
        assert_eq!(buf.offset_to_utf16(buf.content().len()), 4);
        assert_eq!(buf.offset_from_utf16(3), "a🦀".len());

        // Mark IME text after "a🦀"
        buf.move_to("a🦀".len());
        buf.replace_and_mark(None, "nihon", Some(2..5));
        assert_eq!(buf.content(), "a🦀nihonb");
        assert_eq!(buf.marked_range(), Some("a🦀".len().."a🦀nihon".len()));
        assert_eq!(buf.selected_range(), "a🦀ni".len().."a🦀nihon".len());

        // Commit replaces marked range
        buf.replace_range(None, "日本");
        assert_eq!(buf.content(), "a🦀日本b");
        assert_eq!(buf.marked_range(), None);
    }

    #[test]
    fn selection_reversal_and_masked_index_projection() {
        let mut buf = TextBuffer::with_text("p@ss🦀", true);
        // 5 graphemes -> 5 bullets ("•" is 3 bytes in UTF-8)
        let disp = buf.display_text();
        assert_eq!(disp, "•••••");

        // Click at display byte offset 6 (after 2 bullets) maps to raw byte offset 2 ("p@")
        let raw_idx = buf.display_index_to_raw(6);
        assert_eq!(raw_idx, 2);
        assert_eq!(buf.raw_index_to_display(raw_idx), 6);

        // Reversed selection from end back to offset 1
        buf.move_to(buf.content().len());
        buf.select_to(1);
        assert!(buf.selection_reversed());
        assert_eq!(buf.selected_text(), "@ss🦀");
        assert_eq!(buf.display_selected_range(), 3..15);
    }

    #[test]
    fn masked_buffer_zeroizes_content_on_clear_and_redacts_debug() {
        let mut buf = TextBuffer::with_text("EsTc-super-secret-recovery-key", true);
        let dbg = format!("{buf:?}");
        assert!(!dbg.contains("EsTc-super-secret-recovery-key"));
        assert!(dbg.contains("[REDACTED]"));

        let plain = TextBuffer::with_text("visible-room-message", false);
        assert!(format!("{plain:?}").contains("visible-room-message"));

        assert!(!buf.is_empty());
        buf.clear();
        assert!(buf.is_empty());
        assert_eq!(buf.content(), "");
    }

    #[test]
    fn multiline_line_ranges_and_vertical_grapheme_navigation() {
        let empty = TextBuffer::new(false);
        assert_eq!(empty.line_count(), 1);
        assert_eq!(empty.line_ranges(), vec![0..0]);
        assert_eq!(empty.cursor_line_and_col(), (0, 0));

        let mut buf = TextBuffer::with_text("a🦀cd\nhi\n12345", false);
        assert_eq!(buf.line_count(), 3);
        let ranges = buf.line_ranges();
        assert_eq!(ranges.len(), 3);
        assert_eq!(&buf.content()[ranges[0].clone()], "a🦀cd");
        assert_eq!(&buf.content()[ranges[1].clone()], "hi");
        assert_eq!(&buf.content()[ranges[2].clone()], "12345");

        // At end of line 2 ("12345", grapheme col 5)
        assert_eq!(buf.cursor_line_and_col(), (2, 5));
        assert!(!buf.move_vertical(1));

        // Move up to short line 1 ("hi") -> clamps to end of "hi"
        assert!(buf.move_vertical(-1));
        assert_eq!(buf.cursor_line_and_col(), (1, 2));

        // Move up to line 0 ("a🦀cd") -> col 2 grapheme ("a🦀")
        assert!(buf.move_vertical(-1));
        assert_eq!(buf.cursor_line_and_col(), (0, "a🦀".len()));
        assert!(!buf.move_vertical(-1));

        // Move to col 3 on line 0 ("a🦀c"), then down twice to line 2 col 3 ("123")
        buf.move_to("a🦀c".len());
        assert!(buf.move_vertical(1));
        assert_eq!(buf.cursor_line_and_col(), (1, 2));
        assert!(buf.move_vertical(1));
        assert_eq!(buf.cursor_line_and_col(), (2, 2));
    }
}
