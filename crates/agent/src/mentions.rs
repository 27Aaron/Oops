use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tokio::fs;
use tokio::io::AsyncReadExt;

use crate::workspace::{Workspace, display_relative_posix};

/// Maximum total UTF-8 bytes of `@path` files inlined per user turn.
pub const MAX_MENTION_INLINE_BYTES: usize = 24 * 1024;
const MAX_MENTIONS_PER_TURN: usize = 32;
/// Maximum number of `@image` attachments inlined per user turn.
const MAX_MENTION_IMAGES_PER_TURN: usize = 4;
/// Maximum combined raw image bytes inlined via `@image` mentions per user turn (10 MiB).
const MAX_MENTION_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_LINE_COUNT_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DIR_ENTRIES_COUNT: usize = 500;
const LINE_COUNT_BUF_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ParsedMention {
    path: String,
    /// Optional 1-based inclusive line range `(start, end)`.
    line_range: Option<(usize, usize)>,
}

#[cfg(test)]
#[must_use]
fn extract_mentions(prompt: &str) -> Vec<String> {
    extract_parsed_mentions(prompt)
        .into_iter()
        .map(|m| m.path)
        .collect()
}

#[must_use]
fn extract_parsed_mentions(prompt: &str) -> Vec<ParsedMention> {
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
        if raw.is_empty() {
            continue;
        }
        let parsed = parse_mention_token(raw);
        if !parsed.path.is_empty() && seen.insert(parsed.clone()) {
            out.push(parsed);
        }
    }

    out
}

fn parse_mention_token(raw: &str) -> ParsedMention {
    if let Some((path_part, fragment)) = raw.rsplit_once("#L")
        && !path_part.is_empty()
        && let Some(range) = parse_line_range_fragment(fragment)
    {
        return ParsedMention {
            path: path_part.to_string(),
            line_range: Some(range),
        };
    }
    ParsedMention {
        path: raw.to_string(),
        line_range: None,
    }
}

fn parse_line_range_fragment(fragment: &str) -> Option<(usize, usize)> {
    if let Some((start_raw, end_raw)) = fragment.split_once('-') {
        let start: usize = start_raw.parse().ok()?;
        let end_trimmed = end_raw.strip_prefix('L').unwrap_or(end_raw);
        let end: usize = end_trimmed.parse().ok()?;
        if start == 0 || end < start {
            return None;
        }
        Some((start, end))
    } else {
        let line: usize = fragment.parse().ok()?;
        if line == 0 {
            return None;
        }
        Some((line, line))
    }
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
    let mentions = extract_parsed_mentions(prompt);
    if mentions.is_empty() {
        return prompt.to_string();
    }

    let mut remaining_budget = MAX_MENTION_INLINE_BYTES;
    let mut remaining_image_count = MAX_MENTION_IMAGES_PER_TURN;
    let mut remaining_image_bytes = MAX_MENTION_IMAGE_BYTES;
    let mut seen_canonical: HashSet<(PathBuf, Option<(usize, usize)>)> = HashSet::new();
    let mut blocks: Vec<String> = Vec::new();

    for mention in mentions {
        if mention.path.trim().is_empty() {
            continue;
        }
        let Ok(canonical) = workspace.resolve_existing_entry(Some(&mention.path)).await else {
            continue;
        };
        if !seen_canonical.insert((canonical.clone(), mention.line_range)) {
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
        } else if meta.is_file() {
            let block = match mention.line_range {
                Some((start_line, end_line)) => {
                    summarize_or_inline_file_range(
                        &canonical,
                        rel_display,
                        meta.len(),
                        start_line,
                        end_line,
                        &mut remaining_budget,
                    )
                    .await
                }
                None => {
                    summarize_or_inline_file(
                        &canonical,
                        rel_display,
                        meta.len(),
                        &mut remaining_budget,
                        &mut remaining_image_count,
                        &mut remaining_image_bytes,
                    )
                    .await
                }
            };
            if let Some(file_block) = block {
                blocks.push(file_block);
            }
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

async fn summarize_or_inline_file_range(
    canonical: &Path,
    rel: &str,
    byte_len: u64,
    start_line: usize,
    end_line: usize,
    remaining_budget: &mut usize,
) -> Option<String> {
    if byte_len > MAX_LINE_COUNT_FILE_BYTES {
        return Some(format!(
            "<file path=\"{rel}\" bytes=\"{byte_len}\" \
             omitted=\"file exceeds 4 MiB range-read limit; use read(offset/limit) or grep to inspect\" />"
        ));
    }

    let file = fs::File::open(canonical).await.ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_LINE_COUNT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() as u64 > MAX_LINE_COUNT_FILE_BYTES {
        return Some(format!(
            "<file path=\"{rel}\" bytes=\"{}\" \
             omitted=\"file exceeds 4 MiB range-read limit; use read(offset/limit) or grep to inspect\" />",
            bytes.len()
        ));
    }
    if bytes.contains(&0) {
        return Some(format!(
            "<file path=\"{rel}\" bytes=\"{}\" omitted=\"binary file\" />",
            bytes.len()
        ));
    }
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => {
            return Some(format!(
                "<file path=\"{rel}\" bytes=\"{byte_len}\" omitted=\"non-utf8 file\" />"
            ));
        }
    };

    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    if total_lines == 0 || start_line > total_lines {
        return Some(format!(
            "<file path=\"{rel}\" lines=\"{total_lines}\" \
             omitted=\"requested line range L{start_line}-L{end_line} is out of bounds\" />"
        ));
    }

    let actual_end = end_line.min(total_lines);
    let mut slice = String::new();
    for (offset, line) in lines[start_line - 1..actual_end].iter().enumerate() {
        let line_no = start_line + offset;
        slice.push_str(&format!("{line_no}| {line}\n"));
    }

    if slice.len() <= *remaining_budget {
        *remaining_budget = remaining_budget.saturating_sub(slice.len());
        Some(format!(
            "<file path=\"{rel}\" lines=\"{start_line}-{actual_end}\" bytes=\"{}\">\n{slice}</file>",
            slice.len()
        ))
    } else {
        Some(format!(
            "<file path=\"{rel}\" lines=\"{start_line}-{actual_end}\" bytes=\"{}\" \
             omitted=\"exceeds 24 KiB pre-injection budget; use read(offset/limit) or grep to inspect\" />",
            slice.len()
        ))
    }
}

async fn summarize_or_inline_file(
    canonical: &Path,
    rel: &str,
    byte_len: u64,
    remaining_budget: &mut usize,
    remaining_image_count: &mut usize,
    remaining_image_bytes: &mut usize,
) -> Option<String> {
    if crate::media::is_supported_image_extension(canonical) {
        if *remaining_image_count == 0 {
            return Some(format!(
                "<file path=\"{rel}\" bytes=\"{byte_len}\" omitted=\"exceeds per-turn @image attachment limit ({MAX_MENTION_IMAGES_PER_TURN} images); use read to inspect\" />"
            ));
        }
        if byte_len > crate::media::MAX_IMAGE_BYTES {
            return Some(format!(
                "<file path=\"{rel}\" bytes=\"{byte_len}\" omitted=\"image exceeds {} byte limit\" />",
                crate::media::MAX_IMAGE_BYTES
            ));
        }
        if byte_len > *remaining_image_bytes as u64 {
            return Some(format!(
                "<file path=\"{rel}\" bytes=\"{byte_len}\" omitted=\"exceeds per-turn @image byte budget ({MAX_MENTION_IMAGE_BYTES} bytes); use read to inspect\" />"
            ));
        }
        let Ok(bytes) =
            crate::tools::read_file_bytes_bounded(canonical, crate::media::MAX_IMAGE_BYTES).await
        else {
            return Some(format!(
                "<file path=\"{rel}\" bytes=\"{byte_len}\" omitted=\"failed to read image\" />"
            ));
        };
        if bytes.len() > *remaining_image_bytes {
            return Some(format!(
                "<file path=\"{rel}\" bytes=\"{}\" omitted=\"exceeds per-turn @image byte budget ({MAX_MENTION_IMAGE_BYTES} bytes); use read to inspect\" />",
                bytes.len()
            ));
        }
        if let Some(media_type) = crate::media::detect_image_media_type(&bytes) {
            *remaining_image_count = remaining_image_count.saturating_sub(1);
            *remaining_image_bytes = remaining_image_bytes.saturating_sub(bytes.len());
            return Some(crate::media::format_image_block(rel, media_type, &bytes));
        }
    }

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

async fn count_file_lines_bounded(path: &Path, byte_len: u64) -> Option<usize> {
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

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn internal_mention_parsing_and_stream_caps_handle_unicode_and_growing_files() {
        let ws_dir = TempDir::new().expect("ws");
        std::fs::create_dir_all(ws_dir.path().join("src")).expect("mkdir src");

        assert_eq!(
            extract_mentions("请查看\u{3000}@src/small.rs\u{3000}和\u{00A0}@\u{3000}以及@\u{00A0}"),
            vec!["src/small.rs".to_string()]
        );
        assert!(extract_mentions("hello @\u{3000}world @\u{00A0}").is_empty());

        let growing_path = ws_dir.path().join("src/growing.txt");
        std::fs::write(&growing_path, "line\n".repeat(400)).expect("write growing");
        let mut budget = 64usize;
        let mut image_count = 4usize;
        let mut image_bytes = 10 * 1024 * 1024usize;
        let summary = summarize_or_inline_file(
            &growing_path,
            "src/growing.txt",
            0,
            &mut budget,
            &mut image_count,
            &mut image_bytes,
        )
        .await
        .expect("summary for grown file");
        assert_eq!(budget, 64, "grown file must not consume inline budget");
        assert!(summary.contains("omitted=\"exceeds 24 KiB pre-injection budget"));
        assert!(summary.contains("lines=\"400\""));

        let huge_path = ws_dir.path().join("src/huge.log");
        let huge_size = (MAX_LINE_COUNT_FILE_BYTES as usize) + 64;
        std::fs::write(&huge_path, vec![b'a'; huge_size]).expect("write huge");
        assert_eq!(count_file_lines_bounded(&huge_path, 0).await, None);
    }
}
