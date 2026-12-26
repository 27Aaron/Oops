use oops_proto::{ApprovalPreview, OopsError, ToolSpec};
use serde::Deserialize;
use similar::TextDiff;

use crate::llm::BoxFuture;
use crate::tools::{
    BoundedRead, MAX_PREVIEW_DIFF_BYTES, MAX_PREVIEW_FILE_BYTES, Tool, ToolCapability, ToolContext,
    ToolInspection, ToolOutput, atomic_write_file, parse_args, read_regular_file_bounded,
    truncate_diff, truncate_generic,
};
use crate::workspace::WorkspaceRoot;

const MAX_DIFF_BYTES: usize = 32 * 1024;
const MAX_EDIT_FILE_BYTES: u64 = 10 * 1024 * 1024;

pub(crate) struct EditTool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

impl Tool for EditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "Replace an exact string inside a workspace file and return a unified diff. Fails if old_string is missing or ambiguous unless replace_all is true."
                .into(),
            input_schema_json: r#"{"type":"object","properties":{"path":{"type":"string","description":"Relative or workspace-contained path to edit."},"old_string":{"type":"string","description":"Exact text to replace."},"new_string":{"type":"string","description":"Replacement text."},"replace_all":{"type":"boolean","description":"Replace every occurrence when true (default false)."}},"required":["path","old_string","new_string"],"additionalProperties":false}"#
                .into(),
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
        if args.new_string.len() as u64 > MAX_PREVIEW_FILE_BYTES {
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: replacement exceeds preview limit ({} bytes)",
                    args.new_string.len()
                )),
            });
        }

        let updated = if args.replace_all {
            original.replace(&args.old_string, &args.new_string)
        } else {
            original.replacen(&args.old_string, &args.new_string, 1)
        };
        let diff = TextDiff::from_lines(&original, &updated)
            .unified_diff()
            .context_radius(3)
            .header(&format!("a/{rel}"), &format!("b/{rel}"))
            .to_string();
        ToolInspection::Preview(ApprovalPreview::Diff {
            path: rel,
            unified_diff: truncate_diff(diff, MAX_PREVIEW_DIFF_BYTES),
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

                let updated = if args.replace_all {
                    original.replace(&args.old_string, &args.new_string)
                } else {
                    original.replacen(&args.old_string, &args.new_string, 1)
                };

                if let Err(err) = atomic_write_file(&target, updated.as_bytes()) {
                    return Ok(ToolOutput::err(format!("failed to write `{rel}`: {err}")));
                }

                let diff = TextDiff::from_lines(&original, &updated)
                    .unified_diff()
                    .context_radius(3)
                    .header(&format!("a/{rel}"), &format!("b/{rel}"))
                    .to_string();

                Ok(ToolOutput::ok(truncate_diff(diff, MAX_DIFF_BYTES)))
            })
            .await
            .map_err(|err| OopsError::Internal(format!("edit task failed: {err}")))?
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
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
        let dir = std::env::temp_dir().join(format!("oops-edit-{tag}-{nanos}"));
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

        let _ = fs::remove_dir_all(&dir);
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

        let _ = fs::remove_dir_all(&dir);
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

        let out = EditTool
            .execute(
                r#"{"path":"pipe.fifo","old_string":"a","new_string":"b"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("not a regular file"));

        let _ = fs::remove_dir_all(&dir);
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

        let _ = fs::remove_dir_all(&dir);
    }
}
