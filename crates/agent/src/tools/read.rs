use oops_proto::ToolKind;
use serde::Deserialize;
use tokio::fs;

use crate::tools::{
    BoundedReadError, MAX_FILE_READ_BYTES, PreparedTool, ToolOutcome, read_file_string_bounded,
};
use crate::workspace::Workspace;

const DEFAULT_LINE_LIMIT: usize = 200;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

pub(crate) async fn execute(workspace: &Workspace, arguments_json: &str) -> PreparedTool {
    let input = match serde_json::from_str::<ReadInput>(arguments_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Read,
                summary: "read (invalid arguments)".to_string(),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("invalid arguments for `read`: {err}"),
                },
            };
        }
    };

    let offset = input.offset.unwrap_or(1);
    let limit = input.limit.unwrap_or(DEFAULT_LINE_LIMIT);
    if offset == 0 || limit == 0 {
        return PreparedTool::Immediate {
            tool: ToolKind::Read,
            summary: format!("read {}", input.path),
            outcome: ToolOutcome {
                ok: false,
                output: "`offset` and `limit` must be greater than zero".to_string(),
            },
        };
    }

    let resolved = match workspace.resolve_existing_file(&input.path).await {
        Ok(path) => path,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Read,
                summary: format!("read {}", input.path),
                outcome: ToolOutcome {
                    ok: false,
                    output: err,
                },
            };
        }
    };

    let rel = workspace.display_relative(&resolved);
    let summary = format!("read {rel}");

    let meta = match fs::metadata(&resolved).await {
        Ok(meta) => meta,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Read,
                summary,
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("failed to inspect `{rel}`: {err}"),
                },
            };
        }
    };

    if meta.len() > MAX_FILE_READ_BYTES {
        return PreparedTool::Immediate {
            tool: ToolKind::Read,
            summary,
            outcome: ToolOutcome {
                ok: false,
                output: format!(
                    "file `{rel}` ({} bytes) exceeds maximum read limit ({MAX_FILE_READ_BYTES} bytes)",
                    meta.len()
                ),
            },
        };
    }

    let content = match read_file_string_bounded(&resolved, MAX_FILE_READ_BYTES).await {
        Ok(text) => text,
        Err(BoundedReadError::TooLarge) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Read,
                summary,
                outcome: ToolOutcome {
                    ok: false,
                    output: format!(
                        "file `{rel}` exceeds maximum read limit ({MAX_FILE_READ_BYTES} bytes)"
                    ),
                },
            };
        }
        Err(BoundedReadError::Io(err)) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Read,
                summary,
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("failed to read `{rel}` as UTF-8 text: {err}"),
                },
            };
        }
    };

    let lines: Vec<&str> = content.lines().collect();
    let total_lines = lines.len();
    if total_lines == 0 {
        return PreparedTool::Immediate {
            tool: ToolKind::Read,
            summary,
            outcome: ToolOutcome {
                ok: true,
                output: "(empty file)".to_string(),
            },
        };
    }

    let start_idx = offset.saturating_sub(1);
    if start_idx >= total_lines {
        return PreparedTool::Immediate {
            tool: ToolKind::Read,
            summary,
            outcome: ToolOutcome {
                ok: false,
                output: format!(
                    "offset {offset} exceeds total line count ({total_lines}) in `{rel}`"
                ),
            },
        };
    }

    let end_idx = start_idx.saturating_add(limit).min(total_lines);
    let mut output = String::new();
    let mut last_line_shown = start_idx;
    let mut truncated_by_bytes = false;

    for (idx, line) in lines[start_idx..end_idx].iter().enumerate() {
        let line_no = start_idx + idx + 1;
        let formatted = format!("{line_no}| {line}\n");
        if output.len() + formatted.len() > MAX_OUTPUT_BYTES {
            if output.is_empty() {
                let mut cut = MAX_OUTPUT_BYTES.min(formatted.len());
                while cut > 0 && !formatted.is_char_boundary(cut) {
                    cut -= 1;
                }
                output.push_str(&formatted[..cut]);
                if !output.ends_with('\n') {
                    output.push('\n');
                }
                last_line_shown = line_no;
            }
            truncated_by_bytes = true;
            break;
        }
        output.push_str(&formatted);
        last_line_shown = line_no;
    }

    if truncated_by_bytes || end_idx < total_lines {
        output.push_str(&format!(
            "[truncated: showing lines {offset}..{last_line_shown} of {total_lines}]\n"
        ));
    }

    PreparedTool::Immediate {
        tool: ToolKind::Read,
        summary,
        outcome: ToolOutcome { ok: true, output },
    }
}
