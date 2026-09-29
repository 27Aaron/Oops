use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::Composer;

/// Outcome of routing a key event through single-line [`LineInput`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) enum LineInputOutcome {
    Consumed,
    Cancel,
    Submit,
}

/// Shared single-line / readline editing operations decoded from terminal keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadlineEdit {
    MoveLeft,
    MoveRight,
    MoveWordLeft,
    MoveWordRight,
    MoveLineStart,
    MoveLineEnd,
    Backspace,
    Delete,
    DeleteWordBack,
    DeleteWordForward,
    DeleteToLineStart,
    DeleteToLineEnd,
    InsertChar(char),
}

fn decode_readline_edit(key: KeyEvent) -> Option<ReadlineEdit> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let super_key = key.modifiers.contains(KeyModifiers::SUPER);

    if ctrl && !alt && !super_key {
        return match key.code {
            KeyCode::Char('a' | 'A') => Some(ReadlineEdit::MoveLineStart),
            KeyCode::Char('e' | 'E') => Some(ReadlineEdit::MoveLineEnd),
            KeyCode::Char('w' | 'W') | KeyCode::Backspace => Some(ReadlineEdit::DeleteWordBack),
            KeyCode::Char('u' | 'U') => Some(ReadlineEdit::DeleteToLineStart),
            KeyCode::Char('k' | 'K') => Some(ReadlineEdit::DeleteToLineEnd),
            KeyCode::Char('d' | 'D') => Some(ReadlineEdit::Delete),
            KeyCode::Left => Some(ReadlineEdit::MoveWordLeft),
            KeyCode::Right => Some(ReadlineEdit::MoveWordRight),
            KeyCode::Delete => Some(ReadlineEdit::DeleteWordForward),
            _ => None,
        };
    }

    if alt && !ctrl && !super_key {
        return match key.code {
            KeyCode::Left | KeyCode::Char('b' | 'B') => Some(ReadlineEdit::MoveWordLeft),
            KeyCode::Right | KeyCode::Char('f' | 'F') => Some(ReadlineEdit::MoveWordRight),
            KeyCode::Backspace => Some(ReadlineEdit::DeleteWordBack),
            KeyCode::Char('d' | 'D') | KeyCode::Delete => Some(ReadlineEdit::DeleteWordForward),
            _ => None,
        };
    }

    if ctrl || alt || super_key {
        return None;
    }

    match key.code {
        KeyCode::Left => Some(ReadlineEdit::MoveLeft),
        KeyCode::Right => Some(ReadlineEdit::MoveRight),
        KeyCode::Home => Some(ReadlineEdit::MoveLineStart),
        KeyCode::End => Some(ReadlineEdit::MoveLineEnd),
        KeyCode::Backspace => Some(ReadlineEdit::Backspace),
        KeyCode::Delete => Some(ReadlineEdit::Delete),
        KeyCode::Char(ch) if !ch.is_control() => Some(ReadlineEdit::InsertChar(ch)),
        _ => None,
    }
}

/// Bounded single-line UTF-8 text input with cursor navigation and word/line editing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) struct LineInput {
    text: String,
    cursor: usize,
    max_bytes: usize,
}

impl LineInput {
    #[must_use]
    pub(in crate::tui) fn new(max_bytes: usize) -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            max_bytes,
        }
    }

    #[must_use]
    pub(in crate::tui) fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub(in crate::tui) fn cursor_byte(&self) -> usize {
        self.cursor
    }

    /// Handles a key event using shared readline editing semantics.
    pub(in crate::tui) fn handle_key(&mut self, key: KeyEvent) -> LineInputOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);

        if !ctrl && !alt && !super_key {
            match key.code {
                KeyCode::Esc => return LineInputOutcome::Cancel,
                KeyCode::Enter => return LineInputOutcome::Submit,
                _ => {}
            }
        }

        if let Some(edit) = decode_readline_edit(key) {
            match edit {
                ReadlineEdit::MoveLeft => self.move_left(),
                ReadlineEdit::MoveRight => self.move_right(),
                ReadlineEdit::MoveWordLeft => self.move_word_left(),
                ReadlineEdit::MoveWordRight => self.move_word_right(),
                ReadlineEdit::MoveLineStart => self.move_start(),
                ReadlineEdit::MoveLineEnd => self.move_end(),
                ReadlineEdit::Backspace => self.backspace(),
                ReadlineEdit::Delete => self.delete(),
                ReadlineEdit::DeleteWordBack => self.delete_word_back(),
                ReadlineEdit::DeleteWordForward => self.delete_word_forward(),
                ReadlineEdit::DeleteToLineStart => self.delete_to_start(),
                ReadlineEdit::DeleteToLineEnd => self.delete_to_end(),
                ReadlineEdit::InsertChar(ch) => self.insert_char(ch),
            }
        }
        LineInputOutcome::Consumed
    }

    pub(in crate::tui) fn insert_sanitized_paste(&mut self, raw: &str) {
        for ch in raw.chars() {
            let mapped = match ch {
                '\r' | '\n' | '\t' => ' ',
                c if c.is_control() => continue,
                c => c,
            };
            if self.text.len() + mapped.len_utf8() > self.max_bytes {
                break;
            }
            self.text.insert(self.cursor, mapped);
            self.cursor += mapped.len_utf8();
        }
    }

    fn insert_char(&mut self, ch: char) {
        if ch.is_control() || self.text.len() + ch.len_utf8() > self.max_bytes {
            return;
        }
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    fn move_left(&mut self) {
        if let Some((prev, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = prev;
        }
    }

    fn move_right(&mut self) {
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn move_word_left(&mut self) {
        self.cursor = prev_word_boundary(&self.text, self.cursor);
    }

    fn move_word_right(&mut self) {
        self.cursor = next_word_boundary(&self.text, self.cursor);
    }

    fn move_start(&mut self) {
        self.cursor = 0;
    }

    fn move_end(&mut self) {
        self.cursor = self.text.len();
    }

    fn backspace(&mut self) {
        if let Some((prev, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.text.drain(prev..self.cursor);
            self.cursor = prev;
        }
    }

    fn delete(&mut self) {
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.text.drain(self.cursor..self.cursor + ch.len_utf8());
        }
    }

    fn delete_word_back(&mut self) {
        let start = prev_word_boundary(&self.text, self.cursor);
        if start < self.cursor {
            self.text.drain(start..self.cursor);
            self.cursor = start;
        }
    }

    fn delete_word_forward(&mut self) {
        let end = next_word_boundary(&self.text, self.cursor);
        if end > self.cursor {
            self.text.drain(self.cursor..end);
        }
    }

    fn delete_to_start(&mut self) {
        if self.cursor > 0 {
            self.text.drain(..self.cursor);
            self.cursor = 0;
        }
    }

    fn delete_to_end(&mut self) {
        if self.cursor < self.text.len() {
            self.text.truncate(self.cursor);
        }
    }
}

impl Composer {
    /// Applies a text-editing, cursor-motion, newline, or history navigation key.
    ///
    /// Returns `true` if the key was handled (signaling callers to refresh
    /// completion state). App-level chords (`Ctrl+C/L/T/S/G/D-on-empty`,
    /// `Shift+Tab`, plain `Esc`, plain `Enter`, transcript scroll) are handled
    /// by `AppState` before calling this method.
    pub(in crate::tui) fn handle_edit_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);

        if ctrl && !alt && !super_key {
            match key.code {
                KeyCode::Char('j' | 'J') => {
                    self.insert_newline();
                    return true;
                }
                KeyCode::Home => {
                    self.move_doc_start();
                    return true;
                }
                KeyCode::End => {
                    self.move_doc_end();
                    return true;
                }
                _ => {}
            }
        }

        if alt && !ctrl && !super_key && key.code == KeyCode::Enter {
            self.insert_newline();
            return true;
        }

        if !ctrl && !alt && !super_key {
            match key.code {
                KeyCode::Enter if shift => {
                    self.insert_newline();
                    return true;
                }
                KeyCode::Up => {
                    self.move_up_or_history();
                    return true;
                }
                KeyCode::Down => {
                    self.move_down_or_history();
                    return true;
                }
                _ => {}
            }
        }

        let Some(edit) = decode_readline_edit(key) else {
            return false;
        };
        match edit {
            ReadlineEdit::MoveLeft => self.move_left(),
            ReadlineEdit::MoveRight => self.move_right(),
            ReadlineEdit::MoveWordLeft => self.move_word_left(),
            ReadlineEdit::MoveWordRight => self.move_word_right(),
            ReadlineEdit::MoveLineStart => self.move_line_start(),
            ReadlineEdit::MoveLineEnd => self.move_line_end(),
            ReadlineEdit::Backspace => {
                if self.is_shell_mode() && self.is_empty() {
                    self.exit_shell_mode();
                } else {
                    self.backspace();
                }
            }
            ReadlineEdit::Delete => self.delete(),
            ReadlineEdit::DeleteWordBack => self.delete_word_back(),
            ReadlineEdit::DeleteWordForward => self.delete_word_forward(),
            ReadlineEdit::DeleteToLineStart => self.delete_to_line_start(),
            ReadlineEdit::DeleteToLineEnd => self.delete_to_line_end(),
            ReadlineEdit::InsertChar(ch) => self.insert_char(ch),
        }
        true
    }
}

pub(super) fn current_line_start(text: &str, cursor: usize) -> usize {
    text[..cursor].rfind('\n').map_or(0, |idx| idx + 1)
}

pub(super) fn current_line_end(text: &str, cursor: usize) -> usize {
    text[cursor..]
        .find('\n')
        .map_or(text.len(), |rel| cursor + rel)
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric()
}

pub(super) fn prev_word_boundary(text: &str, cursor: usize) -> usize {
    if cursor == 0 {
        return 0;
    }
    let before = &text[..cursor];
    if let Some((idx, '\n')) = before.char_indices().next_back() {
        return idx;
    }

    let line_start = current_line_start(text, cursor);
    let line_slice = &text[line_start..cursor];
    let mut iter = line_slice.char_indices().rev().peekable();

    while let Some(&(_, ch)) = iter.peek() {
        if ch.is_whitespace() {
            iter.next();
        } else {
            break;
        }
    }

    let Some((last_idx, first_ch)) = iter.next() else {
        return line_start;
    };
    let mut start = line_start + last_idx;
    let target_word = is_word_char(first_ch);

    for (idx, ch) in iter {
        if ch.is_whitespace() || is_word_char(ch) != target_word {
            break;
        }
        start = line_start + idx;
    }
    start
}

pub(super) fn next_word_boundary(text: &str, cursor: usize) -> usize {
    if cursor >= text.len() {
        return text.len();
    }
    if text[cursor..].starts_with('\n') {
        return cursor + 1;
    }

    let line_end = current_line_end(text, cursor);
    let line_slice = &text[cursor..line_end];
    let mut iter = line_slice.char_indices().peekable();

    while let Some(&(_, ch)) = iter.peek() {
        if ch.is_whitespace() {
            iter.next();
        } else {
            break;
        }
    }

    let Some(&(_, first_ch)) = iter.peek() else {
        return line_end;
    };
    let target_word = is_word_char(first_ch);

    for (idx, ch) in iter {
        if ch.is_whitespace() || is_word_char(ch) != target_word {
            return cursor + idx;
        }
    }
    line_end
}
