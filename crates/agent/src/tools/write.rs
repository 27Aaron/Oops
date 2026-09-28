use oops_proto::ToolKind;
use serde::Deserialize;
use tokio::fs;

use crate::tools::{
    BoundedReadError, ExpectedFileState, MAX_FILE_READ_BYTES, PendingAction, PreparedCall,
    PreparedMutation, ToolOutcome, read_file_bytes_bounded, render_unified_diff_async,
};
use crate::workspace::Workspace;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteInput {
    path: String,
    content: String,
}

pub(crate) async fn prepare(workspace: &Workspace, arguments_json: &str) -> PreparedCall {
    let input = match serde_json::from_str::<WriteInput>(arguments_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            return PreparedCall::Immediate {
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
            return PreparedCall::Immediate {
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
    let (diff_preview, expected_state) = match fs::metadata(&target_path).await {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let preview = if input.content.len() as u64 > MAX_FILE_READ_BYTES {
                format!(
                    "(new file `{rel}` is {} bytes; diff preview omitted)",
                    input.content.len()
                )
            } else {
                render_unified_diff_async(rel.clone(), String::new(), input.content.clone()).await
            };
            (preview, ExpectedFileState::Missing)
        }
        Ok(meta) if meta.len() > MAX_FILE_READ_BYTES => (
            format!(
                "(existing file `{rel}` is {} bytes -> {} bytes; diff preview omitted)",
                meta.len(),
                input.content.len()
            ),
            ExpectedFileState::OversizedFingerprint {
                len: meta.len(),
                modified: meta.modified().ok(),
            },
        ),
        Ok(meta) => match read_file_bytes_bounded(&target_path, MAX_FILE_READ_BYTES).await {
            Ok(bytes) => {
                let preview = if input.content.len() as u64 > MAX_FILE_READ_BYTES {
                    format!(
                        "(existing file `{rel}` is {} bytes -> {} bytes; diff preview omitted)",
                        meta.len(),
                        input.content.len()
                    )
                } else {
                    match std::str::from_utf8(&bytes) {
                        Ok(existing) => {
                            render_unified_diff_async(
                                rel.clone(),
                                existing.to_string(),
                                input.content.clone(),
                            )
                            .await
                        }
                        Err(_) => format!(
                            "(existing binary file `{rel}` will be overwritten; diff preview unavailable)"
                        ),
                    }
                };
                (preview, ExpectedFileState::ExactBytes(bytes))
            }
            Err(BoundedReadError::TooLarge) => {
                let latest_meta = fs::metadata(&target_path).await.unwrap_or(meta);
                (
                    format!(
                        "(existing file `{rel}` is {} bytes -> {} bytes; diff preview omitted)",
                        latest_meta.len(),
                        input.content.len()
                    ),
                    ExpectedFileState::OversizedFingerprint {
                        len: latest_meta.len(),
                        modified: latest_meta.modified().ok(),
                    },
                )
            }
            Err(BoundedReadError::Io(err)) => {
                return PreparedCall::Immediate {
                    tool: ToolKind::Write,
                    summary: format!("write {rel}"),
                    outcome: ToolOutcome {
                        ok: false,
                        output: format!("failed to inspect existing `{rel}`: {err}"),
                    },
                };
            }
        },
        Err(err) => {
            return PreparedCall::Immediate {
                tool: ToolKind::Write,
                summary: format!("write {rel}"),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("failed to inspect existing `{rel}`: {err}"),
                },
            };
        }
    };

    PreparedCall::Action(PendingAction::Mutation(PreparedMutation {
        tool: ToolKind::Write,
        summary: format!("write {rel}"),
        diff_preview,
        raw_path: input.path,
        resolved_target: target_path,
        expected_state,
        new_content: input.content,
        relative_display: rel,
    }))
}
