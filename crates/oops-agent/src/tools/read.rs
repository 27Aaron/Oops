use std::fs;

use oops_proto::{OopsError, ToolSpec};
use serde::Deserialize;

use crate::llm::BoxFuture;
use crate::tools::{Tool, ToolContext, ToolOutput, parse_args};

const DEFAULT_LINE_LIMIT: usize = 2000;
const MAX_OUTPUT_BYTES: usize = 50 * 1024;
const BINARY_PROBE_BYTES: usize = 8192;

pub struct ReadTool;

#[derive(Deserialize)]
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
            let resolved = match ctx.workspace.resolve_existing(&args.path) {
                Ok(p) => p,
                Err(err) => return Ok(ToolOutput::err(err.to_string())),
            };
            if resolved.is_dir() {
                return Ok(ToolOutput::err(format!(
                    "`{}` is a directory, not a file",
                    args.path
                )));
            }

            let bytes = match fs::read(&resolved) {
                Ok(b) => b,
                Err(err) => return Ok(ToolOutput::err(format!("failed to read file: {err}"))),
            };

            let probe_len = bytes.len().min(BINARY_PROBE_BYTES);
            if bytes[..probe_len].contains(&0) {
                return Ok(ToolOutput::err(format!(
                    "`{}` appears to be a binary file",
                    args.path
                )));
            }
            let text = match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(_) => {
                    return Ok(ToolOutput::err(format!(
                        "`{}` is not valid UTF-8 text (binary or unsupported encoding)",
                        args.path
                    )));
                }
            };

            Ok(ToolOutput::ok(format_lines(
                &text,
                args.offset.unwrap_or(1).max(1),
                args.limit
                    .unwrap_or(DEFAULT_LINE_LIMIT)
                    .clamp(1, DEFAULT_LINE_LIMIT),
                MAX_OUTPUT_BYTES,
            )))
        })
    }
}

fn format_lines(text: &str, offset: usize, limit: usize, max_bytes: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if total == 0 {
        return "(empty file)".to_owned();
    }
    if offset > total {
        return format!("(offset {offset} exceeds total lines {total})");
    }

    let start_idx = offset - 1;
    let mut out = String::new();
    let mut shown = 0usize;
    let mut truncated_by_bytes = false;

    for (idx, line) in lines.iter().enumerate().skip(start_idx).take(limit) {
        let entry = format!("{}| {line}\n", idx + 1);
        if !out.is_empty() && out.len() + entry.len() > max_bytes {
            truncated_by_bytes = true;
            break;
        }
        if out.is_empty() && entry.len() > max_bytes {
            let cut = floor_char_boundary(&entry, max_bytes);
            out.push_str(&entry[..cut]);
            out.push('\n');
            shown += 1;
            truncated_by_bytes = true;
            break;
        }
        out.push_str(&entry);
        shown += 1;
    }

    let end_line = start_idx + shown;
    if truncated_by_bytes || end_line < total {
        out.push_str(&format!(
            "[truncated: showing lines {offset}..={end_line} of {total}]"
        ));
    } else if out.ends_with('\n') {
        out.pop();
    }
    out
}

fn floor_char_boundary(s: &str, max: usize) -> usize {
    let mut idx = max.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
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
        let formatted = format_lines(&content, 1, 2000, MAX_OUTPUT_BYTES);
        assert!(formatted.contains("[truncated:"));
        assert!(formatted.len() <= MAX_OUTPUT_BYTES + 128);

        let _ = fs::remove_dir_all(&dir);
    }
}
