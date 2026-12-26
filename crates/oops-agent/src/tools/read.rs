use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use oops_proto::{OopsError, ToolSpec};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::llm::BoxFuture;
use crate::tools::{
    Tool, ToolCapability, ToolContext, ToolOutput, parse_args, tool_input_schema_json,
};

const DEFAULT_LINE_LIMIT: usize = 2000;
const MAX_OUTPUT_BYTES: usize = 50 * 1024;
const MAX_READ_FILE_BYTES: u64 = 16 * 1024 * 1024;
const BINARY_PROBE_BYTES: usize = 8192;

pub(crate) struct ReadTool;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    #[schemars(description = "Relative or workspace-contained file or directory path to read.")]
    path: String,
    #[serde(default)]
    #[schemars(
        range(min = 1),
        description = "1-based starting line or entry number (default 1)."
    )]
    offset: Option<usize>,
    #[serde(default)]
    #[schemars(
        range(min = 1, max = 2000),
        description = "Maximum number of lines or directory entries to return (default 2000)."
    )]
    limit: Option<usize>,
}

impl Tool for ReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: "Read a UTF-8 text file with 1-based line numbers, or list single-level entries of a directory inside the workspace."
                .into(),
            input_schema_json: tool_input_schema_json::<ReadArgs>(),
        }
    }

    fn capability(&self) -> ToolCapability {
        ToolCapability::ReadOnly
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        Box::pin(async move {
            let args: ReadArgs = match parse_args(input_json) {
                Ok(a) => a,
                Err(out) => return Ok(out),
            };
            let workspace = ctx.workspace.clone();
            let offset = args.offset.unwrap_or(1).max(1);
            let limit = args
                .limit
                .unwrap_or(DEFAULT_LINE_LIMIT)
                .clamp(1, DEFAULT_LINE_LIMIT);
            let path = args.path;

            tokio::task::spawn_blocking(move || {
                let resolved = match workspace.resolve_existing(&path) {
                    Ok(p) => p,
                    Err(err) => return Ok(ToolOutput::err(err.to_string())),
                };
                // 先校验为普通文件，避免打开 FIFO 时阻塞。
                let meta = match fs::symlink_metadata(&resolved) {
                    Ok(m) => m,
                    Err(err) => {
                        return Ok(ToolOutput::err(format!("failed to inspect file: {err}")));
                    }
                };
                if meta.is_dir() {
                    return Ok(read_directory_entries(
                        &resolved,
                        offset,
                        limit,
                        MAX_OUTPUT_BYTES,
                    ));
                }
                if !meta.file_type().is_file() {
                    return Ok(ToolOutput::err(format!("`{path}` is not a regular file")));
                }
                if meta.len() > MAX_READ_FILE_BYTES {
                    return Ok(ToolOutput::err(format!(
                        "`{path}` exceeds maximum readable file size ({MAX_READ_FILE_BYTES} bytes)"
                    )));
                }

                let file = match fs::File::open(&resolved) {
                    Ok(f) => f,
                    Err(err) => return Ok(ToolOutput::err(format!("failed to read file: {err}"))),
                };

                Ok(read_lines_streaming(
                    BufReader::new(file),
                    &path,
                    offset,
                    limit,
                    MAX_OUTPUT_BYTES,
                    MAX_READ_FILE_BYTES,
                ))
            })
            .await
            .map_err(|err| OopsError::Internal(format!("read task failed: {err}")))?
        })
    }
}

fn read_lines_streaming<R: Read>(
    reader: BufReader<R>,
    display_path: &str,
    offset: usize,
    limit: usize,
    max_output_bytes: usize,
    max_file_bytes: u64,
) -> ToolOutput {
    let mut limited = BufReader::new(reader.take(max_file_bytes.saturating_add(1)));
    let mut line_buf = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut probed_bytes: usize = 0;
    let mut total_lines: usize = 0;
    let mut shown: usize = 0;
    let mut truncated_by_bytes = false;
    let mut out = String::new();

    loop {
        line_buf.clear();
        let n = match limited.read_until(b'\n', &mut line_buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) => return ToolOutput::err(format!("failed to read file: {err}")),
        };
        total_bytes = total_bytes.saturating_add(n as u64);
        if total_bytes > max_file_bytes {
            return ToolOutput::err(format!(
                "`{display_path}` exceeds maximum readable file size ({max_file_bytes} bytes)"
            ));
        }

        if probed_bytes < BINARY_PROBE_BYTES {
            let need = (BINARY_PROBE_BYTES - probed_bytes).min(line_buf.len());
            if line_buf[..need].contains(&0) {
                return ToolOutput::err(format!("`{display_path}` appears to be a binary file"));
            }
            probed_bytes += need;
        }

        let mut slice = line_buf.as_slice();
        if let Some(stripped) = slice.strip_suffix(b"\n") {
            slice = stripped.strip_suffix(b"\r").unwrap_or(stripped);
        }

        let line = match std::str::from_utf8(slice) {
            Ok(s) => s,
            Err(_) => {
                return ToolOutput::err(format!(
                    "`{display_path}` is not valid UTF-8 text (binary or unsupported encoding)"
                ));
            }
        };

        total_lines += 1;
        if total_lines < offset || truncated_by_bytes || shown >= limit {
            continue;
        }

        let entry = format!("{total_lines}| {line}\n");
        if !out.is_empty() && out.len() + entry.len() > max_output_bytes {
            truncated_by_bytes = true;
            continue;
        }
        if out.is_empty() && entry.len() > max_output_bytes {
            let cut = entry.floor_char_boundary(max_output_bytes);
            out.push_str(&entry[..cut]);
            out.push('\n');
            shown += 1;
            truncated_by_bytes = true;
            continue;
        }
        out.push_str(&entry);
        shown += 1;
    }

    if total_lines == 0 {
        return ToolOutput::ok("(empty file)");
    }
    if offset > total_lines {
        return ToolOutput::ok(format!(
            "(offset {offset} exceeds total lines {total_lines})"
        ));
    }

    let end_line = offset - 1 + shown;
    if truncated_by_bytes || end_line < total_lines {
        out.push_str(&format!(
            "[truncated: showing lines {offset}..={end_line} of {total_lines}]"
        ));
    } else if out.ends_with('\n') {
        out.pop();
    }
    ToolOutput::ok(out)
}

/// 读取单层目录条目（子目录后缀 `/`，符号链接后缀 `@` 且绝不解引用），按字典序稳定分页输出。
fn read_directory_entries(
    dir: &Path,
    offset: usize,
    limit: usize,
    max_output_bytes: usize,
) -> ToolOutput {
    let iter = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) => return ToolOutput::err(format!("failed to read directory: {err}")),
    };

    let mut entries = Vec::new();
    for item in iter {
        let entry = match item {
            Ok(e) => e,
            Err(err) => return ToolOutput::err(format!("failed to read directory entry: {err}")),
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let suffix = match entry.file_type() {
            Ok(ft) if ft.is_dir() => "/",
            Ok(ft) if ft.is_symlink() => "@",
            _ => "",
        };
        entries.push(format!("{name}{suffix}"));
    }
    entries.sort();

    let total = entries.len();
    if total == 0 {
        return ToolOutput::ok("(empty directory)");
    }
    if offset > total {
        return ToolOutput::ok(format!("(offset {offset} exceeds total entries {total})"));
    }

    let mut out = String::new();
    let mut shown = 0usize;
    let mut truncated_by_bytes = false;
    for (idx, name) in entries.iter().enumerate().skip(offset - 1) {
        if shown >= limit {
            break;
        }
        let line_no = idx + 1;
        let row = format!("{line_no}| {name}\n");
        if !out.is_empty() && out.len() + row.len() > max_output_bytes {
            truncated_by_bytes = true;
            break;
        }
        if out.is_empty() && row.len() > max_output_bytes {
            let cut = row.floor_char_boundary(max_output_bytes);
            out.push_str(&row[..cut]);
            out.push('\n');
            shown += 1;
            truncated_by_bytes = true;
            break;
        }
        out.push_str(&row);
        shown += 1;
    }

    let end_entry = offset - 1 + shown;
    if truncated_by_bytes || end_entry < total {
        out.push_str(&format!(
            "[truncated: showing entries {offset}..={end_entry} of {total}]"
        ));
    } else if out.ends_with('\n') {
        out.pop();
    }
    ToolOutput::ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDir;

    fn make_ctx(tag: &str) -> (TestDir, ToolContext) {
        let dir = TestDir::new(tag);
        let ctx = dir.tool_context();
        (dir, ctx)
    }

    #[tokio::test]
    async fn reads_with_offset_limit_and_truncation() {
        let (dir, ctx) = make_ctx("slice");
        fs::write(dir.join("notes.txt"), "a\nb\nc\nd\ne\n").unwrap();

        let out = ReadTool
            .execute(r#"{"path":"notes.txt","offset":2,"limit":2}"#, &ctx)
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(
            out.content,
            "2| b\n3| c\n[truncated: showing lines 2..=3 of 5]"
        );
    }

    #[tokio::test]
    async fn rejects_binary_and_byte_cap_truncates() {
        let (dir, ctx) = make_ctx("binary");
        fs::write(dir.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();

        let out = ReadTool
            .execute(r#"{"path":"bin.dat"}"#, &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("binary"));

        let big_line = "x".repeat(1000);
        let content = std::iter::repeat_n(big_line.as_str(), 80)
            .collect::<Vec<_>>()
            .join("\n");
        let formatted = read_lines_streaming(
            BufReader::new(std::io::Cursor::new(content.as_bytes())),
            "big.txt",
            1,
            2000,
            MAX_OUTPUT_BYTES,
            MAX_READ_FILE_BYTES,
        );
        assert!(!formatted.is_error);
        assert!(formatted.content.contains("[truncated:"));
        assert!(formatted.content.len() <= MAX_OUTPUT_BYTES + 128);

        let too_big = read_lines_streaming(
            BufReader::new(std::io::Cursor::new(b"0123456789".as_slice())),
            "too_big.txt",
            1,
            10,
            MAX_OUTPUT_BYTES,
            5,
        );
        assert!(too_big.is_error);
        assert!(
            too_big
                .content
                .contains("exceeds maximum readable file size")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_fifo_without_blocking() {
        let (dir, ctx) = make_ctx("fifo");
        let fifo = dir.join("pipe.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());

        let out = ReadTool
            .execute(r#"{"path":"pipe.fifo"}"#, &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("not a regular file"));
    }

    #[tokio::test]
    async fn lists_directory_entries_sorted_with_pagination_and_unfollowed_symlinks() {
        let (dir, ctx) = make_ctx("dir-list");
        fs::create_dir(dir.join("empty_sub")).unwrap();
        fs::create_dir(dir.join("src")).unwrap();
        fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();

        #[cfg(unix)]
        {
            let outside = TestDir::new("dir-list-outside");
            std::os::unix::fs::symlink(outside.join("secret.txt"), dir.join("ext_link")).unwrap();
        }

        let empty_out = ReadTool
            .execute(r#"{"path":"empty_sub"}"#, &ctx)
            .await
            .unwrap();
        assert!(!empty_out.is_error);
        assert_eq!(empty_out.content, "(empty directory)");

        let full_out = ReadTool.execute(r#"{"path":"."}"#, &ctx).await.unwrap();
        assert!(!full_out.is_error);
        #[cfg(unix)]
        assert_eq!(
            full_out.content,
            "1| .gitignore\n2| Cargo.toml\n3| empty_sub/\n4| ext_link@\n5| src/"
        );
        #[cfg(not(unix))]
        assert_eq!(
            full_out.content,
            "1| .gitignore\n2| Cargo.toml\n3| empty_sub/\n4| src/"
        );

        let paged = ReadTool
            .execute(r#"{"path":".","offset":2,"limit":2}"#, &ctx)
            .await
            .unwrap();
        assert!(!paged.is_error);
        assert!(
            paged
                .content
                .starts_with("2| Cargo.toml\n3| empty_sub/\n[truncated: showing entries 2..=3 of ")
        );

        let past_end = ReadTool
            .execute(r#"{"path":".","offset":99}"#, &ctx)
            .await
            .unwrap();
        assert!(!past_end.is_error);
        assert!(past_end.content.contains("offset 99 exceeds total entries"));
    }
}
