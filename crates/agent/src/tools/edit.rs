use oops_proto::ToolKind;
use serde::Deserialize;
use tokio::fs;

use crate::tools::{
    BoundedReadError, ExpectedFileState, MAX_FILE_READ_BYTES, PendingAction, PreparedCall,
    PreparedMutation, ToolOutcome, read_file_string_bounded, render_unified_diff_async,
};
use crate::workspace::Workspace;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditInput {
    path: String,
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

pub(crate) async fn prepare(workspace: &Workspace, arguments_json: &str) -> PreparedCall {
    let input = match serde_json::from_str::<EditInput>(arguments_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            return PreparedCall::Immediate {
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
        return PreparedCall::Immediate {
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
            return PreparedCall::Immediate {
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
            return PreparedCall::Immediate {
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
        return PreparedCall::Immediate {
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

    let old_content = match read_file_string_bounded(&target_path, MAX_FILE_READ_BYTES).await {
        Ok(text) => text,
        Err(BoundedReadError::TooLarge) => {
            return PreparedCall::Immediate {
                tool: ToolKind::Edit,
                summary: format!("edit {rel}"),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!(
                        "file `{rel}` exceeds maximum edit limit ({MAX_FILE_READ_BYTES} bytes)"
                    ),
                },
            };
        }
        Err(BoundedReadError::Io(err)) => {
            return PreparedCall::Immediate {
                tool: ToolKind::Edit,
                summary: format!("edit {rel}"),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("failed to read `{rel}` as UTF-8 text: {err}"),
                },
            };
        }
    };

    let match_count = count_overlapping_matches(&old_content, &input.old_text);
    if match_count == 0 {
        return PreparedCall::Immediate {
            tool: ToolKind::Edit,
            summary: format!("edit {rel}"),
            outcome: ToolOutcome {
                ok: false,
                output: format!("`old_text` was not found in `{rel}`"),
            },
        };
    }
    if !input.replace_all && match_count > 1 {
        return PreparedCall::Immediate {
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

    let new_content = if input.replace_all {
        old_content.replace(&input.old_text, &input.new_text)
    } else {
        old_content.replacen(&input.old_text, &input.new_text, 1)
    };
    let diff_preview =
        render_unified_diff_async(rel.clone(), old_content.clone(), new_content.clone()).await;

    PreparedCall::Action(PendingAction::Mutation(PreparedMutation {
        tool: ToolKind::Edit,
        summary: format!("edit {rel}"),
        diff_preview,
        raw_path: input.path,
        resolved_target: target_path,
        expected_state: ExpectedFileState::ExactBytes(old_content.into_bytes()),
        new_content,
        relative_display: rel,
    }))
}

fn count_overlapping_matches(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let mut count = 0usize;
    let mut rest = haystack;
    while let Some(pos) = rest.find(needle) {
        count += 1;
        let Some(first_ch) = rest[pos..].chars().next() else {
            break;
        };
        rest = &rest[pos + first_ch.len_utf8()..];
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_overlapping_ascii_and_multibyte_utf8_matches() {
        assert_eq!(count_overlapping_matches("foo\nfoo\nfoo", "foo\nfoo"), 2);
        assert_eq!(count_overlapping_matches("ααα", "αα"), 2);
        assert_eq!(count_overlapping_matches("hello world", "world"), 1);
        assert_eq!(count_overlapping_matches("hello", "missing"), 0);
    }
}
