use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tokio::fs;
use tokio::io::AsyncReadExt;

use crate::workspace::{Workspace, display_relative_posix};

/// Maximum total UTF-8 bytes of `@path` files inlined per user turn.
pub const MAX_MENTION_INLINE_BYTES: usize = 24 * 1024;
const MAX_MENTIONS_PER_TURN: usize = 32;
pub(crate) const MAX_LINE_COUNT_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DIR_ENTRIES_COUNT: usize = 500;
const LINE_COUNT_BUF_BYTES: usize = 8 * 1024;

#[must_use]
pub(crate) fn extract_mentions(prompt: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut iter = prompt.char_indices().peekable();

    while let Some((idx, ch)) = iter.next() {
        if out.len() >= MAX_MENTIONS_PER_TURN {
            break;
        }
        if ch != '@' {
            continue;
        }
        let valid_boundary = idx == 0 || is_mention_boundary(prompt[..idx].chars().next_back());
        if !valid_boundary {
            continue;
        }
        let start = idx + ch.len_utf8();
        let mut end = prompt.len();
        while let Some(&(next_idx, next_ch)) = iter.peek() {
            if next_ch.is_whitespace() {
                end = next_idx;
                break;
            }
            iter.next();
        }
        let raw = trim_trailing_punctuation(&prompt[start..end]).trim();
        if !raw.is_empty() && seen.insert(raw.to_string()) {
            out.push(raw.to_string());
        }
    }

    out
}

fn is_mention_boundary(prev: Option<char>) -> bool {
    match prev {
        None => true,
        Some(ch) => {
            ch.is_whitespace() || matches!(ch, '(' | '[' | '{' | '"' | '\'' | '`' | ',' | ':' | ';')
        }
    }
}

fn trim_trailing_punctuation(mut token: &str) -> &str {
    loop {
        if token == "." || token == ".." {
            break;
        }
        let Some(last) = token.chars().next_back() else {
            break;
        };
        if matches!(
            last,
            ',' | ';' | ':' | ')' | ']' | '}' | '"' | '\'' | '`' | '!' | '?' | '.'
        ) {
            token = &token[..token.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    token
}

pub(crate) async fn expand_prompt_mentions(workspace: &Workspace, prompt: &str) -> String {
    let mentions = extract_mentions(prompt);
    if mentions.is_empty() {
        return prompt.to_string();
    }

    let mut remaining_budget = MAX_MENTION_INLINE_BYTES;
    let mut seen_canonical: HashSet<PathBuf> = HashSet::new();
    let mut blocks: Vec<String> = Vec::new();

    for raw in mentions {
        if raw.trim().is_empty() {
            continue;
        }
        let Ok(canonical) = workspace.resolve_existing_entry(Some(&raw)).await else {
            continue;
        };
        if !seen_canonical.insert(canonical.clone()) {
            continue;
        }
        let Ok(meta) = fs::metadata(&canonical).await else {
            continue;
        };

        let rel = display_relative_posix(workspace.root(), &canonical);
        let rel_display = if rel.is_empty() { "." } else { rel.as_str() };

        if meta.is_dir() {
            if let Some(dir_block) = summarize_directory(&canonical, rel_display).await {
                blocks.push(dir_block);
            }
        } else if meta.is_file()
            && let Some(file_block) =
                summarize_or_inline_file(&canonical, rel_display, meta.len(), &mut remaining_budget)
                    .await
        {
            blocks.push(file_block);
        }
    }

    if blocks.is_empty() {
        return prompt.to_string();
    }

    let mut combined = String::with_capacity(prompt.len() + 64);
    combined.push_str(prompt);
    combined.push_str("\n\n[Referenced workspace context]\n");
    combined.push_str(&blocks.join("\n"));
    combined
}

pub(crate) async fn summarize_or_inline_file(
    canonical: &Path,
    rel: &str,
    byte_len: u64,
    remaining_budget: &mut usize,
) -> Option<String> {
    let mut reported_bytes = byte_len;
    if byte_len <= *remaining_budget as u64 {
        let limit = *remaining_budget;
        let file = fs::File::open(canonical).await.ok()?;
        let mut bytes = Vec::new();
        file.take((limit + 1) as u64)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        if bytes.len() <= limit {
            if bytes.contains(&0) {
                return Some(format!(
                    "<file path=\"{rel}\" bytes=\"{}\" omitted=\"binary file\" />",
                    bytes.len()
                ));
            }
            let actual_len = bytes.len();
            return match String::from_utf8(bytes) {
                Ok(text) => {
                    *remaining_budget = remaining_budget.saturating_sub(text.len());
                    let trailing_nl = if text.ends_with('\n') { "" } else { "\n" };
                    Some(format!(
                        "<file path=\"{rel}\" bytes=\"{}\">\n{text}{trailing_nl}</file>",
                        text.len()
                    ))
                }
                Err(_) => Some(format!(
                    "<file path=\"{rel}\" bytes=\"{actual_len}\" omitted=\"non-utf8 file\" />"
                )),
            };
        }
        // File grew past `remaining_budget` between `metadata()` and read; fall back to summary.
        reported_bytes = reported_bytes.max(bytes.len() as u64);
    }

    let lines_attr = match count_file_lines_bounded(canonical, reported_bytes).await {
        Some(lines) => format!(" lines=\"{lines}\""),
        None => String::new(),
    };
    Some(format!(
        "<file path=\"{rel}\" bytes=\"{reported_bytes}\"{lines_attr} \
         omitted=\"exceeds 24 KiB pre-injection budget; use read(offset/limit) or grep to inspect\" />"
    ))
}

pub(crate) async fn count_file_lines_bounded(path: &Path, byte_len: u64) -> Option<usize> {
    if byte_len > MAX_LINE_COUNT_FILE_BYTES {
        return None;
    }
    let file = fs::File::open(path).await.ok()?;
    let mut reader = file.take(MAX_LINE_COUNT_FILE_BYTES + 1);
    let mut buf = [0u8; LINE_COUNT_BUF_BYTES];
    let mut total_read: u64 = 0;
    let mut newlines = 0usize;
    let mut last_byte = 0u8;
    let mut saw_any = false;
    loop {
        let n = reader.read(&mut buf).await.ok()?;
        if n == 0 {
            break;
        }
        total_read = total_read.saturating_add(n as u64);
        if total_read > MAX_LINE_COUNT_FILE_BYTES {
            return None;
        }
        saw_any = true;
        for &b in &buf[..n] {
            if b == b'\n' {
                newlines += 1;
            }
        }
        last_byte = buf[n - 1];
    }
    if !saw_any {
        return Some(0);
    }
    if last_byte != b'\n' {
        newlines += 1;
    }
    Some(newlines)
}

async fn summarize_directory(canonical: &Path, rel: &str) -> Option<String> {
    let mut dir = fs::read_dir(canonical).await.ok()?;
    let mut count = 0usize;
    let mut truncated = false;
    while let Ok(Some(_entry)) = dir.next_entry().await {
        if count >= MAX_DIR_ENTRIES_COUNT {
            truncated = true;
            break;
        }
        count += 1;
    }
    let count_str = if truncated {
        format!("{MAX_DIR_ENTRIES_COUNT}+")
    } else {
        count.to_string()
    };
    Some(format!(
        "<directory path=\"{rel}\" entries=\"{count_str}\" \
         hint=\"use ls, glob, or grep to inspect this directory\" />"
    ))
}
