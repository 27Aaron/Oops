use oops_proto::{ApprovalPreview, OopsError, ToolSpec};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::llm::BoxFuture;
use crate::tools::{
    BoundedRead, MAX_PREVIEW_DIFF_BYTES, MAX_PREVIEW_FILE_BYTES, Tool, ToolCapability, ToolContext,
    ToolInspection, ToolOutput, atomic_write_file, parse_args, read_regular_file_bounded,
    render_unified_diff, tool_input_schema_json, truncate_generic,
};
use crate::workspace::WorkspaceRoot;

const MAX_DIFF_BYTES: usize = 32 * 1024;
const MAX_EDIT_FILE_BYTES: u64 = 10 * 1024 * 1024;

pub(crate) struct EditTool;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    #[schemars(description = "Relative or workspace-contained path to edit.")]
    path: String,
    #[schemars(description = "Exact text to replace.")]
    old_string: String,
    #[schemars(description = "Replacement text.")]
    new_string: String,
    #[serde(default)]
    #[schemars(description = "Replace every occurrence when true (default false).")]
    replace_all: bool,
}

impl Tool for EditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "Replace an exact string inside a workspace file and return a unified diff. Fails if old_string is missing or ambiguous unless replace_all is true."
                .into(),
            input_schema_json: tool_input_schema_json::<EditArgs>(),
        }
    }

    fn capability(&self) -> ToolCapability {
        ToolCapability::FileEdit
    }

    fn inspect(
        &self,
        input_json: &str,
        workspace: &WorkspaceRoot,
        build_preview: bool,
    ) -> ToolInspection {
        let Ok(args) = serde_json::from_str::<EditArgs>(input_json) else {
            return if build_preview {
                ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(input_json),
                })
            } else {
                ToolInspection::Safe
            };
        };
        let resolved = match workspace.resolve_existing(&args.path) {
            Ok(path) => path,
            Err(OopsError::PermissionDenied(reason)) => {
                return ToolInspection::WorkspaceEscape(reason);
            }
            Err(_) => {
                return if build_preview {
                    ToolInspection::Preview(ApprovalPreview::Generic {
                        summary: truncate_generic(&format!("edit {}", args.path)),
                    })
                } else {
                    ToolInspection::Safe
                };
            }
        };
        if !build_preview {
            return ToolInspection::Safe;
        }
        let rel = workspace.display_relative(&resolved);
        let original = match read_regular_file_bounded(&resolved, MAX_PREVIEW_FILE_BYTES) {
            BoundedRead::Text(text) => text,
            BoundedRead::IsDir | BoundedRead::NotRegularFile => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!("edit {rel}: target is not a regular file")),
                });
            }
            BoundedRead::TooLarge(len) => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!(
                        "edit {rel}: file exceeds preview limit ({len} bytes)"
                    )),
                });
            }
            BoundedRead::Binary(len) => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!(
                        "edit {rel}: target is binary/non-UTF-8 ({len} bytes)"
                    )),
                });
            }
            BoundedRead::NotFound | BoundedRead::IoError(_) => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!("edit {rel}")),
                });
            }
        };

        if args.old_string.is_empty() {
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: old_string is empty (edit will fail)"
                )),
            });
        }
        if args.old_string == args.new_string {
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: new_string equals old_string (edit will fail)"
                )),
            });
        }
        let match_count = original.matches(&args.old_string).count();
        if match_count == 0 {
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: old_string not found (edit will fail)"
                )),
            });
        }
        if !args.replace_all && match_count > 1 {
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: conflict - old_string matched {match_count} times with replace_all=false (edit will fail)"
                )),
            });
        }
        let replace_count = if args.replace_all { match_count } else { 1 };
        let Some(expanded_len) = checked_replaced_len(
            original.len(),
            args.old_string.len(),
            args.new_string.len(),
            replace_count,
        ) else {
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: replacement overflows preview limit"
                )),
            });
        };
        if expanded_len as u64 > MAX_PREVIEW_FILE_BYTES {
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: replacement result ({expanded_len} bytes) exceeds preview limit ({MAX_PREVIEW_FILE_BYTES} bytes)"
                )),
            });
        }

        let updated = if args.replace_all {
            original.replace(&args.old_string, &args.new_string)
        } else {
            original.replacen(&args.old_string, &args.new_string, 1)
        };
        ToolInspection::Preview(ApprovalPreview::Diff {
            path: rel.clone(),
            unified_diff: render_unified_diff(&original, &updated, &rel, MAX_PREVIEW_DIFF_BYTES),
        })
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        Box::pin(async move {
            let args: EditArgs = match parse_args(input_json) {
                Ok(a) => a,
                Err(out) => return Ok(out),
            };
            if args.old_string.is_empty() {
                return Ok(ToolOutput::err("old_string must not be empty"));
            }
            if args.old_string == args.new_string {
                return Ok(ToolOutput::err("new_string must differ from old_string"));
            }

            let workspace = ctx.workspace.clone();
            tokio::task::spawn_blocking(move || {
                let target = match workspace.resolve_existing(&args.path) {
                    Ok(p) => p,
                    Err(err) => return Ok(ToolOutput::err(err.to_string())),
                };
                let rel = workspace.display_relative(&target);

                let original = match read_regular_file_bounded(&target, MAX_EDIT_FILE_BYTES) {
                    BoundedRead::Text(text) => text,
                    BoundedRead::IsDir => {
                        return Ok(ToolOutput::err(format!(
                            "`{rel}` is a directory, not a file"
                        )));
                    }
                    BoundedRead::NotRegularFile => {
                        return Ok(ToolOutput::err(format!("`{rel}` is not a regular file")));
                    }
                    BoundedRead::TooLarge(_) => {
                        return Ok(ToolOutput::err(format!(
                            "`{rel}` exceeds maximum editable file size ({MAX_EDIT_FILE_BYTES} bytes)"
                        )));
                    }
                    BoundedRead::Binary(_) => {
                        return Ok(ToolOutput::err(format!(
                            "`{rel}` is not valid UTF-8 text"
                        )));
                    }
                    BoundedRead::NotFound => {
                        return Ok(ToolOutput::err(format!("failed to read `{rel}`: not found")));
                    }
                    BoundedRead::IoError(err) => {
                        return Ok(ToolOutput::err(format!("failed to read `{rel}`: {err}")));
                    }
                };

                let count = original.matches(&args.old_string).count();
                if count == 0 {
                    return Ok(ToolOutput::err(format!("old_string not found in `{rel}`")));
                }
                if count > 1 && !args.replace_all {
                    return Ok(ToolOutput::err(format!(
                        "old_string matched {count} times in `{rel}`; provide more surrounding context or set replace_all=true"
                    )));
                }

                let replace_count = if args.replace_all { count } else { 1 };
                let Some(expanded_len) = checked_replaced_len(
                    original.len(),
                    args.old_string.len(),
                    args.new_string.len(),
                    replace_count,
                ) else {
                    return Ok(ToolOutput::err(format!(
                        "`{rel}` edit result exceeds maximum editable file size ({MAX_EDIT_FILE_BYTES} bytes)"
                    )));
                };
                if expanded_len as u64 > MAX_EDIT_FILE_BYTES {
                    return Ok(ToolOutput::err(format!(
                        "`{rel}` edit result ({expanded_len} bytes) exceeds maximum editable file size ({MAX_EDIT_FILE_BYTES} bytes)"
                    )));
                }

                let updated = if args.replace_all {
                    original.replace(&args.old_string, &args.new_string)
                } else {
                    original.replacen(&args.old_string, &args.new_string, 1)
                };

                if let Err(err) = atomic_write_file(&target, updated.as_bytes()) {
                    return Ok(ToolOutput::err(format!("failed to write `{rel}`: {err}")));
                }

                Ok(ToolOutput::ok(render_unified_diff(
                    &original,
                    &updated,
                    &rel,
                    MAX_DIFF_BYTES,
                )))
            })
            .await
            .map_err(|err| OopsError::Internal(format!("edit task failed: {err}")))?
        })
    }
}

fn checked_replaced_len(
    original_len: usize,
    old_len: usize,
    new_len: usize,
    replace_count: usize,
) -> Option<usize> {
    let removed = replace_count.checked_mul(old_len)?;
    let added = replace_count.checked_mul(new_len)?;
    original_len.checked_sub(removed)?.checked_add(added)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_support::TestDir;

    fn make_ctx(tag: &str) -> (TestDir, ToolContext) {
        let dir = TestDir::new(tag);
        let ctx = dir.tool_context();
        (dir, ctx)
    }

    #[tokio::test]
    async fn replaces_exact_unique_match_and_returns_diff() {
        let (dir, ctx) = make_ctx("unique");
        fs::write(
            dir.join("lib.rs"),
            "fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
        )
        .unwrap();

        let out = EditTool
            .execute(
                r#"{"path":"lib.rs","old_string":"a - b","new_string":"a + b"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert!(out.content.contains("-    a - b"));
        assert!(out.content.contains("+    a + b"));
        assert!(
            fs::read_to_string(dir.join("lib.rs"))
                .unwrap()
                .contains("a + b")
        );
    }

    #[tokio::test]
    async fn rejects_missing_or_ambiguous_unless_replace_all() {
        let (dir, ctx) = make_ctx("ambiguous");
        fs::write(dir.join("a.txt"), "foo\nbar\nfoo\n").unwrap();

        let missing = EditTool
            .execute(
                r#"{"path":"a.txt","old_string":"baz","new_string":"qux"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(missing.is_error);

        let ambiguous = EditTool
            .execute(
                r#"{"path":"a.txt","old_string":"foo","new_string":"baz"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(ambiguous.is_error);
        assert!(ambiguous.content.contains("matched 2 times"));

        let all = EditTool
            .execute(
                r#"{"path":"a.txt","old_string":"foo","new_string":"baz","replace_all":true}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!all.is_error);
        assert_eq!(
            fs::read_to_string(dir.join("a.txt")).unwrap(),
            "baz\nbar\nbaz\n"
        );
    }

    #[tokio::test]
    async fn truncates_large_utf8_diff_safely() {
        let (dir, ctx) = make_ctx("huge-diff");
        let original = "旧行".repeat(12_000);
        let replacement = "新行".repeat(12_000);
        fs::write(dir.join("big.txt"), &original).unwrap();

        let input = serde_json::json!({
            "path": "big.txt",
            "old_string": original,
            "new_string": replacement,
        })
        .to_string();
        let out = EditTool.execute(&input, &ctx).await.unwrap();
        assert!(!out.is_error);
        assert!(out.content.contains("truncated: diff exceeded"));
        assert!(out.content.len() <= MAX_DIFF_BYTES + 128);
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

        let out = EditTool
            .execute(
                r#"{"path":"pipe.fifo","old_string":"a","new_string":"b"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("not a regular file"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_edit_preserves_permissions_and_cleans_temp_files() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, ctx) = make_ctx("perms");
        let script = dir.join("run.sh");
        fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let out = EditTool
            .execute(
                r#"{"path":"run.sh","old_string":"old","new_string":"new"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(
            fs::read_to_string(&script).unwrap(),
            "#!/bin/sh\necho new\n"
        );
        let mode = fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);

        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".oops-tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[tokio::test]
    async fn rejects_replace_all_memory_amplification_in_inspect_and_execute() {
        let (dir, ctx) = make_ctx("amplify");
        fs::write(dir.join("seed.txt"), "a".repeat(5_000)).unwrap();

        let inspect_input = serde_json::json!({
            "path": "seed.txt",
            "old_string": "a",
            "new_string": "x".repeat(200),
            "replace_all": true,
        })
        .to_string();
        let inspection = EditTool.inspect(&inspect_input, &ctx.workspace, true);
        assert!(
            matches!(
                inspection,
                ToolInspection::Preview(ApprovalPreview::Generic { ref summary })
                    if summary.contains("preview limit")
            ),
            "inspect should refuse >256KiB replace_all expansion, got: {inspection:?}"
        );

        let exec_input = serde_json::json!({
            "path": "seed.txt",
            "old_string": "a",
            "new_string": "x".repeat(3_000),
            "replace_all": true,
        })
        .to_string();
        let out = EditTool.execute(&exec_input, &ctx).await.unwrap();
        assert!(out.is_error, "execute should reject >10MiB expansion");
        assert!(out.content.contains("exceeds maximum editable file size"));
        assert_eq!(fs::metadata(dir.join("seed.txt")).unwrap().len(), 5_000);
    }
}
