use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tokio::fs;
use tokio::io::AsyncReadExt;

use crate::workspace::{Workspace, display_relative_posix};

/// Maximum total UTF-8 bytes of `@path` file contents inlined into a single user turn (24 KiB).
pub const MAX_MENTION_INLINE_BYTES: usize = 24 * 1024;
const MAX_MENTIONS_PER_TURN: usize = 32;
const MAX_LINE_COUNT_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DIR_ENTRIES_COUNT: usize = 500;
const LINE_COUNT_BUF_BYTES: usize = 8 * 1024;

/// Extracts candidate `@path` tokens from a user prompt in deterministic first-seen order.
///
/// Ignores email-like tokens (`user@host`) where `@` is immediately preceded by an
/// alphanumeric or path character, strips trailing sentence punctuation, and deduplicates.
#[must_use]
pub(crate) fn extract_mentions(prompt: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let bytes = prompt.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() && out.len() < MAX_MENTIONS_PER_TURN {
        if bytes[i] == b'@' {
            let valid_boundary = i == 0 || is_mention_boundary(prompt[..i].chars().next_back());
            if valid_boundary {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() && !bytes[end].is_ascii_whitespace() {
                    end += 1;
                }
                let raw = trim_trailing_punctuation(&prompt[start..end]);
                if !raw.is_empty() && seen.insert(raw.to_string()) {
                    out.push(raw.to_string());
                }
                i = end;
                continue;
            }
        }
        i += 1;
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

/// Resolves valid `@path` mentions inside `workspace` and appends a bounded context section
/// to the outbound user message without mutating the visible prompt text or system prompt.
///
/// - Small regular UTF-8 files are inlined up to [`MAX_MENTION_INLINE_BYTES`] total per turn.
/// - Larger files, binary files, and directories emit concise metadata headers prompting
///   targeted `read`, `ls`, `glob`, or `grep` calls.
/// - Non-existent tokens, symlinks/paths escaping the workspace boundary, and special files
///   are safely skipped without leaking host filesystem information.
pub(crate) async fn expand_prompt_mentions(workspace: &Workspace, prompt: &str) -> String {
    let mentions = extract_mentions(prompt);
    if mentions.is_empty() {
        return prompt.to_string();
    }

    let mut remaining_budget = MAX_MENTION_INLINE_BYTES;
    let mut seen_canonical: HashSet<PathBuf> = HashSet::new();
    let mut blocks: Vec<String> = Vec::new();

    for raw in mentions {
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

async fn summarize_or_inline_file(
    canonical: &Path,
    rel: &str,
    byte_len: u64,
    remaining_budget: &mut usize,
) -> Option<String> {
    if byte_len <= *remaining_budget as u64 {
        let bytes = fs::read(canonical).await.ok()?;
        if bytes.contains(&0) {
            return Some(format!(
                "<file path=\"{rel}\" bytes=\"{}\" omitted=\"binary file\" />",
                bytes.len()
            ));
        }
        match String::from_utf8(bytes) {
            Ok(text) => {
                if text.len() <= *remaining_budget {
                    *remaining_budget = remaining_budget.saturating_sub(text.len());
                    let trailing_nl = if text.ends_with('\n') { "" } else { "\n" };
                    return Some(format!(
                        "<file path=\"{rel}\" bytes=\"{}\">\n{text}{trailing_nl}</file>",
                        text.len()
                    ));
                }
            }
            Err(_) => {
                return Some(format!(
                    "<file path=\"{rel}\" bytes=\"{byte_len}\" omitted=\"non-utf8 file\" />"
                ));
            }
        }
    }

    let lines_attr = match count_file_lines_bounded(canonical, byte_len).await {
        Some(lines) => format!(" lines=\"{lines}\""),
        None => String::new(),
    };
    Some(format!(
        "<file path=\"{rel}\" bytes=\"{byte_len}\"{lines_attr} \
         omitted=\"exceeds 24 KiB pre-injection budget; use read(offset/limit) or grep to inspect\" />"
    ))
}

async fn count_file_lines_bounded(path: &Path, byte_len: u64) -> Option<usize> {
    if byte_len == 0 {
        return Some(0);
    }
    if byte_len > MAX_LINE_COUNT_FILE_BYTES {
        return None;
    }
    let mut file = fs::File::open(path).await.ok()?;
    let mut buf = [0u8; LINE_COUNT_BUF_BYTES];
    let mut newlines = 0usize;
    let mut last_byte = 0u8;
    let mut saw_any = false;
    loop {
        let n = file.read(&mut buf).await.ok()?;
        if n == 0 {
            break;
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
