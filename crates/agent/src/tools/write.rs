use oops_proto::ToolKind;
use serde::Deserialize;
use tokio::fs;

use crate::tools::{PreparedMutation, PreparedTool, ToolOutcome, render_unified_diff};
use crate::workspace::Workspace;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteInput {
    path: String,
    content: String,
}

pub(crate) async fn prepare(workspace: &Workspace, arguments_json: &str) -> PreparedTool {
    let input = match serde_json::from_str::<WriteInput>(arguments_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Write,
                summary: "write (invalid arguments)".to_string(),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("invalid arguments for `write`: {err}"),
                },
            };
        }
    };

    let target_path = match workspace.resolve_write_target(&input.path).await {
        Ok(path) => path,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Write,
                summary: format!("write {}", input.path),
                outcome: ToolOutcome {
                    ok: false,
                    output: err,
                },
            };
        }
    };

    let rel = workspace.display_relative(&target_path);
    let old_content = match fs::read_to_string(&target_path).await {
        Ok(existing) => existing,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Write,
                summary: format!("write {rel}"),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("failed to inspect existing `{rel}`: {err}"),
                },
            };
        }
    };

    let diff_preview = render_unified_diff(&rel, &old_content, &input.content);

    PreparedTool::Mutation(PreparedMutation {
        tool: ToolKind::Write,
        summary: format!("write {rel}"),
        diff_preview,
        target_path,
        new_content: input.content,
        relative_display: rel,
    })
}
