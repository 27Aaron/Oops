const MAX_HISTORY_ENTRIES: usize = 200;
pub(super) const LARGE_PASTE_LINE_THRESHOLD: usize = 10;
pub(super) const LARGE_PASTE_BYTE_THRESHOLD: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PastedSegment {
    token: String,
    content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StashedDraft {
    text: String,
    cursor: usize,
    pasted_segments: Vec<PastedSegment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ManualStashOutcome {
    Stashed,
    Restored,
    Empty,
}

/// Bounded single-line UTF-8 text input with cursor navigation and word/line editing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LineInput {
    text: String,
    cursor: usize,
    max_bytes: usize,
}

impl LineInput {
    #[must_use]
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            max_bytes,
        }
    }

    #[must_use]
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub(super) fn cursor_byte(&self) -> usize {
        self.cursor
    }

    pub(super) fn insert_char(&mut self, ch: char) {
        if ch.is_control() || self.text.len() + ch.len_utf8() > self.max_bytes {
            return;
        }
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    pub(super) fn insert_sanitized_paste(&mut self, raw: &str) {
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

    pub(super) fn move_left(&mut self) {
        if let Some((prev, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = prev;
        }
    }

    pub(super) fn move_right(&mut self) {
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    pub(super) fn move_word_left(&mut self) {
        self.cursor = prev_word_boundary(&self.text, self.cursor);
    }

    pub(super) fn move_word_right(&mut self) {
        self.cursor = next_word_boundary(&self.text, self.cursor);
    }

    pub(super) fn move_start(&mut self) {
        self.cursor = 0;
    }

    pub(super) fn move_end(&mut self) {
        self.cursor = self.text.len();
    }

    pub(super) fn backspace(&mut self) {
        if let Some((prev, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.text.drain(prev..self.cursor);
            self.cursor = prev;
        }
    }

    pub(super) fn delete(&mut self) {
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.text.drain(self.cursor..self.cursor + ch.len_utf8());
        }
    }

    pub(super) fn delete_word_back(&mut self) {
        let start = prev_word_boundary(&self.text, self.cursor);
        if start < self.cursor {
            self.text.drain(start..self.cursor);
            self.cursor = start;
        }
    }

    pub(super) fn delete_word_forward(&mut self) {
        let end = next_word_boundary(&self.text, self.cursor);
        if end > self.cursor {
            self.text.drain(self.cursor..end);
        }
    }

    pub(super) fn delete_to_start(&mut self) {
        if self.cursor > 0 {
            self.text.drain(..self.cursor);
            self.cursor = 0;
        }
    }

    pub(super) fn delete_to_end(&mut self) {
        if self.cursor < self.text.len() {
            self.text.truncate(self.cursor);
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum ComposerMode {
    #[default]
    Prompt,
    Shell,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Composer {
    mode: ComposerMode,
    text: String,
    // Always on a UTF-8 char boundary in `text`.
    cursor: usize,
    preferred_col: Option<usize>,
    history: Vec<String>,
    shell_history: Vec<String>,
    history_index: Option<usize>,
    draft_stash: Option<StashedDraft>,
    manual_stash: Option<StashedDraft>,
    pasted_segments: Vec<PastedSegment>,
    next_paste_id: usize,
}

impl Composer {
    #[must_use]
    pub(super) fn is_shell_mode(&self) -> bool {
        self.mode == ComposerMode::Shell
    }

    pub(super) fn enter_shell_mode(&mut self) {
        self.mode = ComposerMode::Shell;
        self.history_index = None;
        self.draft_stash = None;
        self.preferred_col = None;
    }

    pub(super) fn exit_shell_mode(&mut self) {
        self.mode = ComposerMode::Prompt;
        self.history_index = None;
        self.draft_stash = None;
        self.preferred_col = None;
    }

    #[must_use]
    pub(super) fn shell_history(&self) -> &[String] {
        &self.shell_history
    }

    pub(super) fn seed_shell_history(&mut self, command: &str) {
        let trimmed = command.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(pos) = self.shell_history.iter().position(|c| c == trimmed) {
            self.shell_history.remove(pos);
        }
        self.shell_history.push(trimmed.to_string());
        if self.shell_history.len() > MAX_HISTORY_ENTRIES {
            let excess = self.shell_history.len() - MAX_HISTORY_ENTRIES;
            self.shell_history.drain(..excess);
        }
    }

    #[must_use]
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub(super) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    #[must_use]
    pub(super) fn cursor_byte(&self) -> usize {
        self.cursor
    }

    #[must_use]
    pub(super) fn has_manual_stash(&self) -> bool {
        self.manual_stash.is_some()
    }

    #[must_use]
    pub(super) fn active_paste_tokens(&self) -> Vec<&str> {
        self.pasted_segments
            .iter()
            .map(|seg| seg.token.as_str())
            .collect()
    }

    pub(super) fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.preferred_col = None;
        self.history_index = None;
        self.draft_stash = None;
        self.pasted_segments.clear();
    }

    pub(super) fn set_text(&mut self, text: String) {
        self.text = text;
        self.cursor = self.text.len();
        self.preferred_col = None;
        self.history_index = None;
        self.draft_stash = None;
        self.pasted_segments.clear();
    }

    pub(super) fn apply_external_editor_text(&mut self, raw: &str) {
        let normalized = normalize_paste(raw);
        let trimmed_eof = normalized
            .strip_suffix('\n')
            .unwrap_or(normalized.as_str())
            .to_string();
        self.set_text(trimmed_eof);
    }

    pub(super) fn toggle_manual_stash(&mut self) -> ManualStashOutcome {
        if !self.text.is_empty() {
            self.manual_stash = Some(StashedDraft {
                text: std::mem::take(&mut self.text),
                cursor: self.cursor,
                pasted_segments: std::mem::take(&mut self.pasted_segments),
            });
            self.cursor = 0;
            self.preferred_col = None;
            self.history_index = None;
            self.draft_stash = None;
            ManualStashOutcome::Stashed
        } else if let Some(stashed) = self.manual_stash.take() {
            self.text = stashed.text;
            self.cursor = stashed.cursor.min(self.text.len());
            self.pasted_segments = stashed.pasted_segments;
            self.preferred_col = None;
            self.history_index = None;
            self.draft_stash = None;
            ManualStashOutcome::Restored
        } else {
            ManualStashOutcome::Empty
        }
    }

    pub(super) fn seed_history(&mut self, prompt: &str) {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) == Some(prompt) {
            return;
        }
        self.history.push(prompt.to_string());
        if self.history.len() > MAX_HISTORY_ENTRIES {
            let excess = self.history.len() - MAX_HISTORY_ENTRIES;
            self.history.drain(..excess);
        }
    }

    pub(super) fn insert_char(&mut self, ch: char) {
        self.detach_history();
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
        self.preferred_col = None;
    }

    pub(super) fn insert_paste(&mut self, raw: &str) -> bool {
        let normalized = normalize_paste(raw);
        if normalized.is_empty() {
            return false;
        }
        let line_count = normalized.split('\n').count();
        if line_count > LARGE_PASTE_LINE_THRESHOLD || normalized.len() > LARGE_PASTE_BYTE_THRESHOLD
        {
            self.detach_history();
            let token = self.allocate_paste_token(line_count, normalized.len());
            self.text.insert_str(self.cursor, &token);
            self.cursor += token.len();
            self.pasted_segments.push(PastedSegment {
                token,
                content: normalized,
            });
            self.preferred_col = None;
            return true;
        }

        self.detach_history();
        self.text.insert_str(self.cursor, &normalized);
        self.cursor += normalized.len();
        self.preferred_col = None;
        false
    }

    fn allocate_paste_token(&mut self, line_count: usize, byte_len: usize) -> String {
        loop {
            self.next_paste_id = self.next_paste_id.saturating_add(1);
            let id = self.next_paste_id;
            let token = if line_count > 1 {
                format!("[Pasted #{id} · {line_count} lines]")
            } else {
                format!("[Pasted #{id} · {byte_len} bytes]")
            };
            if !self.text.contains(&token)
                && !self.pasted_segments.iter().any(|seg| seg.token == token)
            {
                return token;
            }
        }
    }

    pub(super) fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    /// Converts a trailing `\` immediately before the cursor into a newline.
    pub(super) fn convert_trailing_backslash_to_newline(&mut self) -> bool {
        if !self.text[..self.cursor].ends_with('\\') {
            return false;
        }
        self.detach_history();
        let slash_idx = self.cursor - 1;
        self.text.replace_range(slash_idx..self.cursor, "\n");
        self.preferred_col = None;
        true
    }

    pub(super) fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.detach_history();
        if let Some((start, end)) = self.badge_ending_at(self.cursor) {
            self.text.drain(start..end);
            self.cursor = start;
            self.prune_unused_segments();
            self.preferred_col = None;
            return;
        }
        if let Some((prev_idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.text.drain(prev_idx..self.cursor);
            self.cursor = prev_idx;
            self.prune_unused_segments();
        }
        self.preferred_col = None;
    }

    pub(super) fn delete(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        self.detach_history();
        if let Some((start, end)) = self.badge_starting_at(self.cursor) {
            self.text.drain(start..end);
            self.prune_unused_segments();
            self.preferred_col = None;
            return;
        }
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.text.drain(self.cursor..self.cursor + ch.len_utf8());
            self.prune_unused_segments();
        }
        self.preferred_col = None;
    }

    pub(super) fn delete_word_back(&mut self) {
        if let Some((start, end)) = self.badge_ending_at(self.cursor) {
            self.detach_history();
            self.text.drain(start..end);
            self.cursor = start;
            self.prune_unused_segments();
            self.preferred_col = None;
            return;
        }
        let mut start = prev_word_boundary(&self.text, self.cursor);
        if let Some((badge_start, _)) = self.badge_containing(start) {
            start = badge_start;
        }
        if start < self.cursor {
            self.detach_history();
            self.text.drain(start..self.cursor);
            self.cursor = start;
            self.prune_unused_segments();
            self.preferred_col = None;
        }
    }

    pub(super) fn delete_word_forward(&mut self) {
        if let Some((start, end)) = self.badge_starting_at(self.cursor) {
            self.detach_history();
            self.text.drain(start..end);
            self.prune_unused_segments();
            self.preferred_col = None;
            return;
        }
        let mut end = next_word_boundary(&self.text, self.cursor);
        if let Some((_, badge_end)) = self.badge_containing(end) {
            end = badge_end;
        }
        if end > self.cursor {
            self.detach_history();
            self.text.drain(self.cursor..end);
            self.prune_unused_segments();
            self.preferred_col = None;
        }
    }

    pub(super) fn delete_to_line_start(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let line_start = current_line_start(&self.text, self.cursor);
        let remove_from = if self.cursor == line_start {
            line_start.saturating_sub(1)
        } else {
            line_start
        };
        if remove_from < self.cursor {
            self.detach_history();
            self.text.drain(remove_from..self.cursor);
            self.cursor = remove_from;
            self.prune_unused_segments();
            self.preferred_col = None;
        }
    }

    pub(super) fn delete_to_line_end(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let line_end = current_line_end(&self.text, self.cursor);
        let remove_to = if self.cursor == line_end {
            (line_end + 1).min(self.text.len())
        } else {
            line_end
        };
        if remove_to > self.cursor {
            self.detach_history();
            self.text.drain(self.cursor..remove_to);
            self.prune_unused_segments();
            self.preferred_col = None;
        }
    }

    pub(super) fn move_left(&mut self) {
        if let Some((start, _)) = self.badge_ending_at(self.cursor) {
            self.cursor = start;
            self.preferred_col = None;
            return;
        }
        if let Some((prev_idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = prev_idx;
            if let Some((start, _)) = self.badge_containing(self.cursor) {
                self.cursor = start;
            }
        }
        self.preferred_col = None;
    }

    pub(super) fn move_right(&mut self) {
        if let Some((_, end)) = self.badge_starting_at(self.cursor) {
            self.cursor = end;
            self.preferred_col = None;
            return;
        }
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
            if let Some((_, end)) = self.badge_containing(self.cursor) {
                self.cursor = end;
            }
        }
        self.preferred_col = None;
    }

    pub(super) fn move_word_left(&mut self) {
        if let Some((start, _)) = self.badge_ending_at(self.cursor) {
            self.cursor = start;
        } else {
            self.cursor = prev_word_boundary(&self.text, self.cursor);
            if let Some((start, _)) = self.badge_containing(self.cursor) {
                self.cursor = start;
            }
        }
        self.preferred_col = None;
    }

    pub(super) fn move_word_right(&mut self) {
        if let Some((_, end)) = self.badge_starting_at(self.cursor) {
            self.cursor = end;
        } else {
            self.cursor = next_word_boundary(&self.text, self.cursor);
            if let Some((_, end)) = self.badge_containing(self.cursor) {
                self.cursor = end;
            }
        }
        self.preferred_col = None;
    }

    pub(super) fn move_line_start(&mut self) {
        self.cursor = current_line_start(&self.text, self.cursor);
        self.preferred_col = None;
    }

    pub(super) fn move_line_end(&mut self) {
        self.cursor = current_line_end(&self.text, self.cursor);
        self.preferred_col = None;
    }

    pub(super) fn move_doc_start(&mut self) {
        self.cursor = 0;
        self.preferred_col = None;
    }

    pub(super) fn move_doc_end(&mut self) {
        self.cursor = self.text.len();
        self.preferred_col = None;
    }

    pub(super) fn move_up_or_history(&mut self) -> bool {
        let lines = line_byte_ranges(&self.text);
        let (row, col_chars) = cursor_row_and_col(&self.text, self.cursor, &lines);
        if row > 0 {
            let target_col = self.preferred_col.unwrap_or(col_chars);
            self.preferred_col = Some(target_col);
            let (start, end) = lines[row - 1];
            self.cursor = byte_offset_for_char_col(&self.text[start..end], start, target_col);
            if let Some((badge_start, _)) = self.badge_containing(self.cursor) {
                self.cursor = badge_start;
            }
            return true;
        }

        let active_history = if self.mode == ComposerMode::Shell {
            &self.shell_history
        } else {
            &self.history
        };
        if active_history.is_empty() {
            return false;
        }
        let next_idx = match self.history_index {
            None => {
                self.draft_stash = Some(StashedDraft {
                    text: self.text.clone(),
                    cursor: self.cursor,
                    pasted_segments: std::mem::take(&mut self.pasted_segments),
                });
                active_history.len() - 1
            }
            Some(0) => return false,
            Some(idx) => idx - 1,
        };
        self.history_index = Some(next_idx);
        self.text = active_history[next_idx].clone();
        // Place cursor at the end of the first line so repeated `Up` presses continue cycling.
        self.cursor = self.text.find('\n').unwrap_or(self.text.len());
        self.preferred_col = None;
        true
    }

    pub(super) fn move_down_or_history(&mut self) -> bool {
        let lines = line_byte_ranges(&self.text);
        let (row, col_chars) = cursor_row_and_col(&self.text, self.cursor, &lines);
        if row + 1 < lines.len() {
            let target_col = self.preferred_col.unwrap_or(col_chars);
            self.preferred_col = Some(target_col);
            let (start, end) = lines[row + 1];
            self.cursor = byte_offset_for_char_col(&self.text[start..end], start, target_col);
            if let Some((badge_start, _)) = self.badge_containing(self.cursor) {
                self.cursor = badge_start;
            }
            return true;
        }

        let Some(idx) = self.history_index else {
            return false;
        };
        let active_history = if self.mode == ComposerMode::Shell {
            &self.shell_history
        } else {
            &self.history
        };
        if idx + 1 < active_history.len() {
            let next_idx = idx + 1;
            self.history_index = Some(next_idx);
            self.text = active_history[next_idx].clone();
            self.cursor = self.text.len();
        } else {
            self.history_index = None;
            if let Some(stashed) = self.draft_stash.take() {
                self.text = stashed.text;
                self.cursor = self.text.len();
                self.pasted_segments = stashed.pasted_segments;
            } else {
                self.text.clear();
                self.cursor = 0;
                self.pasted_segments.clear();
            }
        }
        self.preferred_col = None;
        true
    }

    #[must_use]
    pub(super) fn active_mention_query(&self) -> Option<(usize, &str)> {
        let prefix = &self.text[..self.cursor];
        let token_start = prefix
            .char_indices()
            .rev()
            .find(|&(_, ch)| ch.is_whitespace())
            .map(|(idx, ch)| idx + ch.len_utf8())
            .unwrap_or(0);
        let token = &prefix[token_start..];
        let rel_at = token.rfind('@')?;
        let at_byte = token_start + rel_at;
        if at_byte > 0 {
            let prev = self.text[..at_byte].chars().next_back()?;
            let boundary = prev.is_whitespace()
                || matches!(prev, '(' | '[' | '{' | '"' | '\'' | '`' | ',' | ':' | ';');
            if !boundary {
                return None;
            }
        }
        let query = &self.text[at_byte + 1..self.cursor];
        if query.chars().any(char::is_whitespace) {
            return None;
        }
        Some((at_byte, query))
    }

    pub(super) fn replace_range(&mut self, start_byte: usize, end_byte: usize, replacement: &str) {
        if start_byte > end_byte
            || end_byte > self.text.len()
            || !self.text.is_char_boundary(start_byte)
            || !self.text.is_char_boundary(end_byte)
        {
            return;
        }
        self.detach_history();
        self.text.replace_range(start_byte..end_byte, replacement);
        self.cursor = start_byte + replacement.len();
        self.prune_unused_segments();
        self.preferred_col = None;
    }

    #[must_use]
    pub(super) fn expanded_text(&self) -> String {
        if self.pasted_segments.is_empty() {
            return self.text.clone();
        }
        let mut out = String::with_capacity(self.text.len());
        let mut pos = 0usize;
        while pos < self.text.len() {
            let rest = &self.text[pos..];
            let earliest = self
                .pasted_segments
                .iter()
                .filter_map(|seg| rest.find(&seg.token).map(|rel| (rel, seg)))
                .min_by_key(|(rel, _)| *rel);
            if let Some((rel, seg)) = earliest {
                out.push_str(&rest[..rel]);
                out.push_str(&seg.content);
                pos += rel + seg.token.len();
            } else {
                out.push_str(rest);
                break;
            }
        }
        out
    }

    pub(super) fn take_prompt(&mut self) -> Option<String> {
        let prompt = self.expanded_text();
        if prompt.trim().is_empty() {
            return None;
        }
        self.text.clear();
        self.cursor = 0;
        self.preferred_col = None;
        self.history_index = None;
        self.draft_stash = None;
        self.pasted_segments.clear();
        self.seed_history(&prompt);
        Some(prompt)
    }

    pub(super) fn take_shell_command(&mut self) -> Option<String> {
        let command = self.expanded_text();
        if command.trim().is_empty() {
            return None;
        }
        self.mode = ComposerMode::Prompt;
        self.text.clear();
        self.cursor = 0;
        self.preferred_col = None;
        self.history_index = None;
        self.draft_stash = None;
        self.pasted_segments.clear();
        self.seed_shell_history(&command);
        Some(command)
    }

    fn detach_history(&mut self) {
        if self.history_index.is_some() {
            self.history_index = None;
            self.draft_stash = None;
        }
    }

    fn badge_ending_at(&self, cursor: usize) -> Option<(usize, usize)> {
        self.pasted_segments.iter().find_map(|seg| {
            let start = cursor.checked_sub(seg.token.len())?;
            (self.text.get(start..cursor) == Some(seg.token.as_str())).then_some((start, cursor))
        })
    }

    fn badge_starting_at(&self, cursor: usize) -> Option<(usize, usize)> {
        self.pasted_segments.iter().find_map(|seg| {
            let end = cursor.checked_add(seg.token.len())?;
            (self.text.get(cursor..end) == Some(seg.token.as_str())).then_some((cursor, end))
        })
    }

    fn badge_containing(&self, pos: usize) -> Option<(usize, usize)> {
        self.pasted_segments.iter().find_map(|seg| {
            let start = self.text.find(&seg.token)?;
            let end = start + seg.token.len();
            (start < pos && pos < end).then_some((start, end))
        })
    }

    fn prune_unused_segments(&mut self) {
        self.pasted_segments
            .retain(|seg| self.text.contains(&seg.token));
    }
}

fn normalize_paste(raw: &str) -> String {
    let mut normalized = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                normalized.push('\n');
            }
            '\n' => normalized.push('\n'),
            '\t' => normalized.push_str("    "),
            c if c.is_control() => {}
            c => normalized.push(c),
        }
    }
    normalized
}

fn current_line_start(text: &str, cursor: usize) -> usize {
    text[..cursor].rfind('\n').map_or(0, |idx| idx + 1)
}

fn current_line_end(text: &str, cursor: usize) -> usize {
    text[cursor..]
        .find('\n')
        .map_or(text.len(), |rel| cursor + rel)
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric()
}

fn prev_word_boundary(text: &str, cursor: usize) -> usize {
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

fn next_word_boundary(text: &str, cursor: usize) -> usize {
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

fn line_byte_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in text.char_indices() {
        if ch == '\n' {
            ranges.push((start, idx));
            start = idx + 1;
        }
    }
    ranges.push((start, text.len()));
    ranges
}

fn cursor_row_and_col(text: &str, cursor: usize, lines: &[(usize, usize)]) -> (usize, usize) {
    for (row, &(start, end)) in lines.iter().enumerate() {
        if cursor >= start && cursor <= end {
            let col_chars = text[start..cursor].chars().count();
            return (row, col_chars);
        }
    }
    let last_row = lines.len().saturating_sub(1);
    let (start, end) = lines[last_row];
    (last_row, text[start..end].chars().count())
}

fn byte_offset_for_char_col(line: &str, line_start_byte: usize, target_col: usize) -> usize {
    for (col, (byte_idx, _)) in line.char_indices().enumerate() {
        if col == target_col {
            return line_start_byte + byte_idx;
        }
    }
    line_start_byte + line.len()
}
