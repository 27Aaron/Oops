use oops_proto::ToolKind;
use serde::Deserialize;
use tokio::fs;

use crate::tools::{
    ExpectedFileState, MAX_FILE_READ_BYTES, PreparedMutation, PreparedTool, ToolOutcome,
    render_unified_diff_async,
};
use crate::workspace::Workspace;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditInput {
    path: String,
    old_text: String,
    new_text: String,
}

pub(crate) async fn prepare(workspace: &Workspace, arguments_json: &str) -> PreparedTool {
    let input = match serde_json::from_str::<EditInput>(arguments_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Edit,
                summary: "edit (invalid arguments)".to_string(),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("invalid arguments for `edit`: {err}"),
                },
            };
        }
    };

    if input.old_text.is_empty() {
        return PreparedTool::Immediate {
            tool: ToolKind::Edit,
            summary: format!("edit {}", input.path),
            outcome: ToolOutcome {
                ok: false,
                output: "`old_text` must not be empty".to_string(),
            },
        };
    }

    let target_path = match workspace.resolve_existing_file(&input.path).await {
        Ok(path) => path,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Edit,
                summary: format!("edit {}", input.path),
                outcome: ToolOutcome {
                    ok: false,
                    output: err,
                },
            };
        }
    };

    let rel = workspace.display_relative(&target_path);
    let meta = match fs::metadata(&target_path).await {
        Ok(meta) => meta,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Edit,
                summary: format!("edit {rel}"),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("failed to inspect `{rel}`: {err}"),
                },
            };
        }
    };
    if meta.len() > MAX_FILE_READ_BYTES {
        return PreparedTool::Immediate {
            tool: ToolKind::Edit,
            summary: format!("edit {rel}"),
            outcome: ToolOutcome {
                ok: false,
                output: format!(
                    "file `{rel}` ({} bytes) exceeds maximum edit limit ({MAX_FILE_READ_BYTES} bytes)",
                    meta.len()
                ),
            },
        };
    }

    let old_content = match fs::read_to_string(&target_path).await {
        Ok(text) => text,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Edit,
                summary: format!("edit {rel}"),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("failed to read `{rel}` as UTF-8 text: {err}"),
                },
            };
        }
    };

    let match_count = old_content.matches(&input.old_text).count();
    if match_count == 0 {
        return PreparedTool::Immediate {
            tool: ToolKind::Edit,
            summary: format!("edit {rel}"),
            outcome: ToolOutcome {
                ok: false,
                output: format!("`old_text` was not found in `{rel}`"),
            },
        };
    }
    if match_count > 1 {
        return PreparedTool::Immediate {
            tool: ToolKind::Edit,
            summary: format!("edit {rel}"),
            outcome: ToolOutcome {
                ok: false,
                output: format!(
                    "`old_text` matched {match_count} locations in `{rel}`; include more surrounding context to make the match unique"
                ),
            },
        };
    }

    let new_content = old_content.replacen(&input.old_text, &input.new_text, 1);
    let diff_preview =
        render_unified_diff_async(rel.clone(), old_content.clone(), new_content.clone()).await;

    PreparedTool::Mutation(PreparedMutation {
        tool: ToolKind::Edit,
        summary: format!("edit {rel}"),
        diff_preview,
        raw_path: input.path,
        resolved_target: target_path,
        expected_state: ExpectedFileState::ExactBytes(old_content.into_bytes()),
        new_content,
        relative_display: rel,
    })
}
