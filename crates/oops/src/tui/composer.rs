const MAX_HISTORY_ENTRIES: usize = 200;
const MAX_MENTION_RESULTS: usize = 40;

/// Interactive `@path` completion popup anchored above the composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionPopup {
    /// Byte offset of the leading `@` character in the composer text.
    pub at_byte: usize,
    /// Query substring typed after `@` up to the cursor.
    pub query: String,
    /// Ranked workspace-relative path candidates matching `query`.
    pub matches: Vec<String>,
    /// Currently highlighted index inside `matches`.
    pub selected: usize,
}

impl MentionPopup {
    /// Returns the currently highlighted path candidate, if any.
    #[must_use]
    pub fn selected_path(&self) -> Option<&str> {
        self.matches.get(self.selected).map(String::as_str)
    }

    pub fn select_prev(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub fn select_next(&mut self) {
        if self.selected + 1 < self.matches.len() {
            self.selected += 1;
        }
    }
}

/// Multi-line UTF-8-safe prompt composer with vertical navigation and draft-preserving history.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Composer {
    text: String,
    /// Byte offset into `text` (always on a valid UTF-8 char boundary).
    cursor: usize,
    /// Desired character column preserved across consecutive vertical moves.
    preferred_col: Option<usize>,
    /// Previously submitted prompts (oldest to newest).
    history: Vec<String>,
    /// Active recall position in `history`, or `None` when editing the live draft.
    history_index: Option<usize>,
    /// Unsent draft preserved while cycling through `history`.
    draft_stash: String,
}

impl Composer {
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn cursor_byte(&self) -> usize {
        self.cursor
    }

    /// Seeds a prior user prompt into history (for example from replayed session history)
    /// without altering the current draft.
    pub fn seed_history(&mut self, prompt: &str) {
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

    pub fn insert_char(&mut self, ch: char) {
        self.detach_history();
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
        self.preferred_col = None;
    }

    pub fn insert_str(&mut self, raw: &str) {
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
        if normalized.is_empty() {
            return;
        }
        self.detach_history();
        self.text.insert_str(self.cursor, &normalized);
        self.cursor += normalized.len();
        self.preferred_col = None;
    }

    pub fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.detach_history();
        if let Some((prev_idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.text.drain(prev_idx..self.cursor);
            self.cursor = prev_idx;
        }
        self.preferred_col = None;
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        self.detach_history();
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.text.drain(self.cursor..self.cursor + ch.len_utf8());
        }
        self.preferred_col = None;
    }

    pub fn move_left(&mut self) {
        if let Some((prev_idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = prev_idx;
        }
        self.preferred_col = None;
    }

    pub fn move_right(&mut self) {
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
        self.preferred_col = None;
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
        self.preferred_col = None;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.text.len();
        self.preferred_col = None;
    }

    /// Moves the cursor up one logical line; when already on the top line, recalls an older
    /// prompt from history while stashing the unsent draft.
    pub fn move_up_or_history(&mut self) -> bool {
        let lines = line_byte_ranges(&self.text);
        let (row, col_chars) = cursor_row_and_col(&self.text, self.cursor, &lines);
        if row > 0 {
            let target_col = self.preferred_col.unwrap_or(col_chars);
            self.preferred_col = Some(target_col);
            let (start, end) = lines[row - 1];
            self.cursor = byte_offset_for_char_col(&self.text[start..end], start, target_col);
            return true;
        }

        if self.history.is_empty() {
            return false;
        }
        let next_idx = match self.history_index {
            None => {
                self.draft_stash = self.text.clone();
                self.history.len() - 1
            }
            Some(0) => return false,
            Some(idx) => idx - 1,
        };
        self.history_index = Some(next_idx);
        self.text = self.history[next_idx].clone();
        // Place cursor at the end of the first line so repeated `Up` presses continue cycling.
        self.cursor = self.text.find('\n').unwrap_or(self.text.len());
        self.preferred_col = None;
        true
    }

    /// Moves the cursor down one logical line; when already on the bottom line, moves forward
    /// through recalled history and restores the stashed draft at the tail.
    pub fn move_down_or_history(&mut self) -> bool {
        let lines = line_byte_ranges(&self.text);
        let (row, col_chars) = cursor_row_and_col(&self.text, self.cursor, &lines);
        if row + 1 < lines.len() {
            let target_col = self.preferred_col.unwrap_or(col_chars);
            self.preferred_col = Some(target_col);
            let (start, end) = lines[row + 1];
            self.cursor = byte_offset_for_char_col(&self.text[start..end], start, target_col);
            return true;
        }

        let Some(idx) = self.history_index else {
            return false;
        };
        if idx + 1 < self.history.len() {
            let next_idx = idx + 1;
            self.history_index = Some(next_idx);
            self.text = self.history[next_idx].clone();
            self.cursor = self.text.len();
        } else {
            self.history_index = None;
            self.text = std::mem::take(&mut self.draft_stash);
            self.cursor = self.text.len();
        }
        self.preferred_col = None;
        true
    }

    /// Detects an active `@<query>` mention immediately preceding the cursor, if any.
    ///
    /// Returns `(at_byte_offset, query_slice)` only when `@` starts at a clean word/delimiter
    /// boundary so email addresses (`user@host`) never trigger file completion.
    #[must_use]
    pub fn active_mention_query(&self) -> Option<(usize, &str)> {
        let prefix = &self.text[..self.cursor];
        let token_start = prefix
            .char_indices()
            .rev()
            .find(|&(_, ch)| ch.is_whitespace())
            .map(|(idx, ch)| idx + ch.len_utf8())
            .unwrap_or(0);
        let token = &prefix[token_start..];
        let rel_at = token.find('@')?;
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

    /// Replaces `start_byte..end_byte` with `replacement` and moves the cursor to the end
    /// of the inserted text.
    pub fn replace_range(&mut self, start_byte: usize, end_byte: usize, replacement: &str) {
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
        self.preferred_col = None;
    }

    pub fn take_prompt(&mut self) -> Option<String> {
        if self.text.trim().is_empty() {
            return None;
        }
        let prompt = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.preferred_col = None;
        self.history_index = None;
        self.draft_stash.clear();
        self.seed_history(&prompt);
        Some(prompt)
    }

    fn detach_history(&mut self) {
        if self.history_index.is_some() {
            self.history_index = None;
            self.draft_stash.clear();
        }
    }
}

/// Filters and ranks workspace-relative paths against a fuzzy `@path` query.
#[must_use]
pub fn fuzzy_match_paths(candidates: &[String], query: &str) -> Vec<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return candidates
            .iter()
            .take(MAX_MENTION_RESULTS)
            .cloned()
            .collect();
    }

    let query_lower: Vec<char> = trimmed.to_ascii_lowercase().chars().collect();
    let mut scored: Vec<(i32, &str)> = candidates
        .iter()
        .filter_map(|path| fuzzy_score(path, &query_lower).map(|score| (score, path.as_str())))
        .collect();

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    scored
        .into_iter()
        .take(MAX_MENTION_RESULTS)
        .map(|(_, path)| path.to_string())
        .collect()
}

fn fuzzy_score(candidate: &str, query: &[char]) -> Option<i32> {
    let lower_chars: Vec<char> = candidate.to_ascii_lowercase().chars().collect();
    let mut q_idx = 0usize;
    let mut score: i32 = 0;
    let mut prev_matched = false;
    let file_name_start = candidate
        .rfind('/')
        .map(|pos| candidate[..=pos].chars().count())
        .unwrap_or(0);

    for (idx, &ch) in lower_chars.iter().enumerate() {
        if q_idx < query.len() && ch == query[q_idx] {
            score += 10;
            if prev_matched {
                score += 8;
            }
            if idx == 0
                || idx == file_name_start
                || matches!(lower_chars[idx - 1], '/' | '_' | '-' | '.')
            {
                score += 12;
            }
            if idx >= file_name_start {
                score += 4;
            }
            q_idx += 1;
            prev_matched = true;
        } else {
            prev_matched = false;
        }
    }

    if q_idx != query.len() {
        return None;
    }

    // Prefer shorter, tighter matches when scores tie.
    let len_penalty = i32::try_from(lower_chars.len()).unwrap_or(i32::MAX / 4);
    Some(score * 4 - len_penalty)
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
