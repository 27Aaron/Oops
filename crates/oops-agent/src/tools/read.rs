use std::fs;
use std::io::{BufRead, BufReader, Read};

use oops_proto::{OopsError, ToolSpec};
use serde::Deserialize;

use crate::llm::BoxFuture;
use crate::tools::{Tool, ToolCapability, ToolContext, ToolOutput, parse_args};

const DEFAULT_LINE_LIMIT: usize = 2000;
const MAX_OUTPUT_BYTES: usize = 50 * 1024;
const MAX_READ_FILE_BYTES: u64 = 16 * 1024 * 1024;
const BINARY_PROBE_BYTES: usize = 8192;

pub(crate) struct ReadTool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

impl Tool for ReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: "Read a UTF-8 text file inside the workspace with 1-based line numbers."
                .into(),
            input_schema_json: r#"{"type":"object","properties":{"path":{"type":"string","description":"Relative or workspace-contained path to read."},"offset":{"type":"integer","minimum":1,"description":"1-based starting line number (default 1)."},"limit":{"type":"integer","minimum":1,"maximum":2000,"description":"Maximum number of lines to return (default 2000)."}},"required":["path"],"additionalProperties":false}"#
                .into(),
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
                let meta = match fs::symlink_metadata(&resolved) {
                    Ok(m) => m,
                    Err(err) => {
                        return Ok(ToolOutput::err(format!("failed to inspect file: {err}")));
                    }
                };
                if meta.is_dir() {
                    return Ok(ToolOutput::err(format!(
                        "`{path}` is a directory, not a file"
                    )));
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::workspace::WorkspaceRoot;

    fn make_ctx(tag: &str) -> (PathBuf, ToolContext) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("oops-read-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let workspace = WorkspaceRoot::new(&dir).unwrap();
        (
            dir,
            ToolContext {
                workspace,
                cancel: CancellationToken::new(),
            },
        )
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

        let _ = fs::remove_dir_all(&dir);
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

        let _ = fs::remove_dir_all(&dir);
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

        let _ = fs::remove_dir_all(&dir);
    }
}
