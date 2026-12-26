use ratatui::text::Span;

use crate::interactive::sanitize_paste_text;
use crate::tui::history::InputHistory;

const MAX_PASTE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InputLayout {
    pub(crate) lines: Vec<String>,
    pub(crate) cursor_row: usize,
    pub(crate) cursor_col: usize,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct InputEditor {
    pub(crate) text: String,
    pub(crate) cursor: usize,
    pub(crate) history: InputHistory,
}

impl InputEditor {
    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.text
    }

    pub(crate) fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.text.len();
        self.history.reset_navigation();
    }

    pub(crate) fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.history.reset_navigation();
    }

    pub(crate) fn insert_char(&mut self, c: char) {
        self.history.reset_navigation();
        self.clamp_cursor();
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    /// 净化控制字符并截断至 `MAX_PASTE_BYTES` 后插入光标处。
    pub(crate) fn insert_paste(&mut self, raw: &str) -> bool {
        if raw.is_empty() {
            return false;
        }
        let sanitized = sanitize_paste_text(raw);
        let cut = sanitized.floor_char_boundary(MAX_PASTE_BYTES);
        let clean = &sanitized[..cut];
        if clean.is_empty() {
            return false;
        }
        self.history.reset_navigation();
        self.clamp_cursor();
        self.text.insert_str(self.cursor, clean);
        self.cursor += clean.len();
        true
    }

    /// 若光标前为单个续行反斜杠 `\`（非 `\\`），移除它并插入换行。
    pub(crate) fn expand_trailing_backslash_newline(&mut self) -> bool {
        self.clamp_cursor();
        let before = &self.text[..self.cursor];
        let trailing_slashes = before.bytes().rev().take_while(|&b| b == b'\\').count();
        if trailing_slashes % 2 == 1 {
            self.history.reset_navigation();
            let slash_pos = self.cursor - 1;
            self.text.replace_range(slash_pos..self.cursor, "\n");
            true
        } else {
            false
        }
    }

    pub(crate) fn delete_char_before(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        self.history.reset_navigation();
        let prev = self.text.floor_char_boundary(self.cursor.saturating_sub(1));
        self.text.drain(prev..self.cursor);
        self.cursor = prev;
    }

    pub(crate) fn delete_char_at(&mut self) {
        self.clamp_cursor();
        if self.cursor >= self.text.len() {
            return;
        }
        self.history.reset_navigation();
        let next = self
            .text
            .ceil_char_boundary((self.cursor + 1).min(self.text.len()));
        self.text.drain(self.cursor..next);
    }

    pub(crate) fn delete_word_before(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        self.history.reset_navigation();
        let target = prev_word_boundary(&self.text, self.cursor);
        self.text.drain(target..self.cursor);
        self.cursor = target;
    }

    pub(crate) fn delete_word_after(&mut self) {
        self.clamp_cursor();
        if self.cursor >= self.text.len() {
            return;
        }
        self.history.reset_navigation();
        let target = next_word_boundary(&self.text, self.cursor);
        self.text.drain(self.cursor..target);
    }

    pub(crate) fn kill_to_line_start(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        self.history.reset_navigation();
        let line_start = self.current_line_start();
        let target = if line_start == self.cursor {
            self.cursor.saturating_sub(1)
        } else {
            line_start
        };
        self.text.drain(target..self.cursor);
        self.cursor = target;
    }

    pub(crate) fn kill_to_line_end(&mut self) {
        self.clamp_cursor();
        if self.cursor >= self.text.len() {
            return;
        }
        self.history.reset_navigation();
        let line_end = self.current_line_end();
        let target = if line_end == self.cursor {
            (self.cursor + 1).min(self.text.len())
        } else {
            line_end
        };
        self.text.drain(self.cursor..target);
    }

    pub(crate) fn move_left(&mut self) {
        self.clamp_cursor();
        self.history.reset_navigation();
        if self.cursor > 0 {
            self.cursor = self.text.floor_char_boundary(self.cursor.saturating_sub(1));
        }
    }

    pub(crate) fn move_right(&mut self) {
        self.clamp_cursor();
        self.history.reset_navigation();
        if self.cursor < self.text.len() {
            self.cursor = self
                .text
                .ceil_char_boundary((self.cursor + 1).min(self.text.len()));
        }
    }

    pub(crate) fn move_word_left(&mut self) {
        self.clamp_cursor();
        self.history.reset_navigation();
        self.cursor = prev_word_boundary(&self.text, self.cursor);
    }

    pub(crate) fn move_word_right(&mut self) {
        self.clamp_cursor();
        self.history.reset_navigation();
        self.cursor = next_word_boundary(&self.text, self.cursor);
    }

    pub(crate) fn move_line_start(&mut self) {
        self.clamp_cursor();
        self.history.reset_navigation();
        self.cursor = self.current_line_start();
    }

    pub(crate) fn move_line_end(&mut self) {
        self.clamp_cursor();
        self.history.reset_navigation();
        self.cursor = self.current_line_end();
    }

    pub(crate) fn move_up_or_history(&mut self) {
        self.clamp_cursor();
        if !self.history.is_navigating() && self.move_cursor_vertical(-1) {
            return;
        }
        if let Some(prev) = self.history.prev(&self.text) {
            self.text = prev;
            self.cursor = self.text.len();
        }
    }

    pub(crate) fn move_down_or_history(&mut self) {
        self.clamp_cursor();
        if !self.history.is_navigating() && self.move_cursor_vertical(1) {
            return;
        }
        if let Some(next) = self.history.next() {
            self.text = next;
            self.cursor = self.text.len();
        }
    }

    pub(crate) fn layout(&self, inner_width: usize) -> InputLayout {
        layout_input(&self.text, self.cursor, inner_width)
    }

    fn clamp_cursor(&mut self) {
        let len = self.text.len();
        if self.cursor > len {
            self.cursor = len;
        } else if !self.text.is_char_boundary(self.cursor) {
            self.cursor = self.text.floor_char_boundary(self.cursor);
        }
    }

    fn current_line_start(&self) -> usize {
        self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |idx| idx + 1)
    }

    fn current_line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |rel| self.cursor + rel)
    }

    /// 在多行输入草稿中按逻辑行上下移动光标；若已在首/末行则返回 `false` 以便回退历史翻阅。
    fn move_cursor_vertical(&mut self, dir: isize) -> bool {
        if !self.text.contains('\n') {
            return false;
        }
        let line_start = self.current_line_start();
        let line_end = self.current_line_end();
        let col_chars = self.text[line_start..self.cursor].chars().count();

        let (target_start, target_end) = if dir < 0 {
            if line_start == 0 {
                return false;
            }
            let prev_end = line_start - 1;
            let prev_start = self.text[..prev_end].rfind('\n').map_or(0, |idx| idx + 1);
            (prev_start, prev_end)
        } else {
            if line_end >= self.text.len() {
                return false;
            }
            let next_start = line_end + 1;
            let next_end = self.text[next_start..]
                .find('\n')
                .map_or(self.text.len(), |rel| next_start + rel);
            (next_start, next_end)
        };

        let target_line = &self.text[target_start..target_end];
        let byte_offset = target_line
            .char_indices()
            .nth(col_chars)
            .map_or(target_line.len(), |(off, _)| off);
        self.cursor = target_start + byte_offset;
        true
    }
}

pub(crate) fn char_display_width(c: char) -> usize {
    let mut buf = [0u8; 4];
    Span::raw(&*c.encode_utf8(&mut buf)).width()
}

/// 按终端显示宽度折行输入文本并定位光标，兼容 CJK 宽字符与末尾换行。
pub(crate) fn layout_input(input: &str, cursor: usize, inner_width: usize) -> InputLayout {
    let max_width = inner_width.max(1);
    let clamped_cursor = cursor.min(input.len());
    let mut lines = vec![String::new()];
    let mut cur_col = 0usize;
    let mut cursor_row = 0usize;
    let mut cursor_col = 0usize;
    let mut cursor_recorded = false;

    for (byte_idx, ch) in input.char_indices() {
        if ch == '\n' {
            if !cursor_recorded && byte_idx >= clamped_cursor {
                cursor_row = lines.len().saturating_sub(1);
                cursor_col = cur_col;
                cursor_recorded = true;
            }
            lines.push(String::new());
            cur_col = 0;
            continue;
        }
        if ch == '\r' {
            if !cursor_recorded && byte_idx >= clamped_cursor {
                cursor_row = lines.len().saturating_sub(1);
                cursor_col = cur_col;
                cursor_recorded = true;
            }
            continue;
        }

        let display_str = if ch == '\t' {
            "    ".to_owned()
        } else if ch.is_control() {
            String::new()
        } else {
            ch.to_string()
        };
        let w = if ch == '\t' {
            4
        } else if ch.is_control() {
            0
        } else {
            char_display_width(ch)
        };

        if cur_col > 0 && cur_col.saturating_add(w) > max_width {
            lines.push(String::new());
            cur_col = 0;
        }
        if !cursor_recorded && byte_idx >= clamped_cursor {
            cursor_row = lines.len().saturating_sub(1);
            cursor_col = cur_col;
            cursor_recorded = true;
        }
        if let Some(last) = lines.last_mut() {
            last.push_str(&display_str);
        }
        cur_col = cur_col.saturating_add(w);
    }

    if !cursor_recorded {
        cursor_row = lines.len().saturating_sub(1);
        cursor_col = cur_col;
    }

    InputLayout {
        lines,
        cursor_row,
        cursor_col,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Space,
    Word,
    Punct,
}

fn char_class(ch: char) -> CharClass {
    if ch.is_whitespace() {
        CharClass::Space
    } else if ch.is_alphanumeric() || ch == '_' {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

fn prev_word_boundary(text: &str, cursor: usize) -> usize {
    let mut iter = text[..cursor].char_indices().rev().peekable();
    // 若紧邻换行符则仅跨过该换行符，避免 Ctrl+W 一次吞掉上一行词。
    if let Some(&(idx, '\n')) = iter.peek() {
        return idx;
    }
    while let Some(&(_, ch)) = iter.peek() {
        if ch == '\n' || char_class(ch) != CharClass::Space {
            break;
        }
        iter.next();
    }
    let Some(&(_, first)) = iter.peek() else {
        return text[..cursor].rfind('\n').map_or(0, |idx| idx + 1);
    };
    if first == '\n' {
        return text[..cursor].rfind('\n').map_or(0, |idx| idx + 1);
    }
    let target_class = char_class(first);
    let mut pos = cursor;
    while let Some(&(idx, ch)) = iter.peek() {
        if char_class(ch) != target_class {
            break;
        }
        pos = idx;
        iter.next();
    }
    pos
}

fn next_word_boundary(text: &str, cursor: usize) -> usize {
    let mut iter = text[cursor..].char_indices().peekable();
    if let Some(&(_, '\n')) = iter.peek() {
        return cursor + 1;
    }
    while let Some(&(_, ch)) = iter.peek() {
        if ch == '\n' || char_class(ch) != CharClass::Space {
            break;
        }
        iter.next();
    }
    let Some(&(rel, first)) = iter.peek() else {
        return text.len();
    };
    if first == '\n' {
        return cursor + rel;
    }
    let target_class = char_class(first);
    let mut end = cursor + rel;
    for (idx, ch) in iter {
        if char_class(ch) != target_class {
            break;
        }
        end = cursor + idx + ch.len_utf8();
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_readline_word_and_line_editing_across_utf8_and_multiline() {
        let mut ed = InputEditor::default();
        ed.set_text("hello world\nfoo bar baz");

        ed.move_line_start();
        assert_eq!(ed.cursor, "hello world\n".len());
        ed.move_line_end();
        assert_eq!(ed.cursor, ed.text.len());

        ed.delete_word_before();
        assert_eq!(ed.text, "hello world\nfoo bar ");

        ed.delete_word_before();
        assert_eq!(ed.text, "hello world\nfoo ");

        ed.kill_to_line_start();
        assert_eq!(ed.text, "hello world\n");

        ed.move_left();
        ed.move_word_left();
        assert_eq!(ed.cursor, "hello ".len());
        ed.kill_to_line_end();
        assert_eq!(ed.text, "hello \n");

        ed.move_line_start();
        ed.delete_word_after();
        assert_eq!(ed.text, " \n");
    }

    #[test]
    fn expands_odd_trailing_backslash_into_newline() {
        let mut ed = InputEditor::default();
        ed.set_text(r"line1\");
        assert!(ed.expand_trailing_backslash_newline());
        assert_eq!(ed.text, "line1\n");

        ed.set_text(r"line1\\");
        assert!(!ed.expand_trailing_backslash_newline());
        assert_eq!(ed.text, r"line1\\");
    }

    #[test]
    fn computes_cjk_cursor_trailing_newline_and_soft_wrap() {
        let layout = layout_input("你好a", "你好".len(), 10);
        assert_eq!(layout.lines, vec!["你好a"]);
        assert_eq!(layout.cursor_row, 0);
        assert_eq!(layout.cursor_col, 4);

        let trailing = layout_input("abc\n", 4, 10);
        assert_eq!(trailing.lines, vec!["abc", ""]);
        assert_eq!(trailing.cursor_row, 1);
        assert_eq!(trailing.cursor_col, 0);

        let wrapped = layout_input("中文测试", "中文测试".len(), 5);
        assert_eq!(wrapped.lines, vec!["中文", "测试"]);
        assert_eq!(wrapped.cursor_row, 1);
        assert_eq!(wrapped.cursor_col, 4);

        let on_wrapped_char = layout_input("中文测试", "中文".len(), 5);
        assert_eq!(on_wrapped_char.cursor_row, 1);
        assert_eq!(on_wrapped_char.cursor_col, 0);
    }
}
