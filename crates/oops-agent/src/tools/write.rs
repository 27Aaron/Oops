use std::fs;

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

pub(crate) struct WriteTool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
}

impl Tool for WriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "Create or overwrite a file inside the workspace, creating parent directories as needed."
                .into(),
            input_schema_json: r#"{"type":"object","properties":{"path":{"type":"string","description":"Relative or workspace-contained path to write."},"content":{"type":"string","description":"Complete file contents."}},"required":["path","content"],"additionalProperties":false}"#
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
        let Ok(args) = serde_json::from_str::<WriteArgs>(input_json) else {
            return if build_preview {
                ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(input_json),
                })
            } else {
                ToolInspection::Safe
            };
        };
        let target = match workspace.resolve_for_write(&args.path) {
            Ok(path) => path,
            Err(OopsError::PermissionDenied(reason)) => {
                return ToolInspection::WorkspaceEscape(reason);
            }
            Err(_) => {
                return if build_preview {
                    ToolInspection::Preview(ApprovalPreview::Generic {
                        summary: truncate_generic(&format!("write {}", args.path)),
                    })
                } else {
                    ToolInspection::Safe
                };
            }
        };
        if !build_preview {
            return ToolInspection::Safe;
        }
        let rel = workspace.display_relative(&target);
        let original = match read_regular_file_bounded(&target, MAX_PREVIEW_FILE_BYTES) {
            BoundedRead::NotFound => String::new(),
            BoundedRead::Text(text) => text,
            BoundedRead::IsDir | BoundedRead::NotRegularFile => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!(
                        "write {rel}: existing target is not a regular file"
                    )),
                });
            }
            BoundedRead::TooLarge(len) => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!(
                        "overwrite existing file {rel} ({len} bytes) with {} bytes (diff omitted)",
                        args.content.len()
                    )),
                });
            }
            BoundedRead::Binary(len) => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!(
                        "overwrite existing binary/non-UTF-8 file {rel} ({len} bytes) with {} bytes",
                        args.content.len()
                    )),
                });
            }
            BoundedRead::IoError(msg) => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!(
                        "overwrite existing file {rel} (unreadable: {msg}) with {} bytes",
                        args.content.len()
                    )),
                });
            }
        };

        if args.content.len() as u64 > MAX_PREVIEW_FILE_BYTES {
            let action = if original.is_empty() {
                "write"
            } else {
                "overwrite"
            };
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "{action} {rel} ({} bytes; diff omitted)",
                    args.content.len()
                )),
            });
        }

        let diff = TextDiff::from_lines(&original, &args.content)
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
            let args: WriteArgs = match parse_args(input_json) {
                Ok(a) => a,
                Err(out) => return Ok(out),
            };
            let workspace = ctx.workspace.clone();
            tokio::task::spawn_blocking(move || {
                let target = match workspace.resolve_for_write(&args.path) {
                    Ok(p) => p,
                    Err(err) => return Ok(ToolOutput::err(err.to_string())),
                };
                let rel = workspace.display_relative(&target);

                match fs::symlink_metadata(&target) {
                    Ok(meta) if meta.is_dir() => {
                        return Ok(ToolOutput::err(format!(
                            "`{rel}` is a directory, not a file"
                        )));
                    }
                    Ok(meta) if !meta.file_type().is_file() => {
                        return Ok(ToolOutput::err(format!("`{rel}` is not a regular file")));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Ok(ToolOutput::err(format!(
                            "failed to inspect target `{rel}`: {err}"
                        )));
                    }
                }

                if let Some(parent) = target.parent()
                    && let Err(err) = fs::create_dir_all(parent)
                {
                    return Ok(ToolOutput::err(format!(
                        "failed to create parent directory: {err}"
                    )));
                }

                if let Err(err) = atomic_write_file(&target, args.content.as_bytes()) {
                    return Ok(ToolOutput::err(format!("failed to write file: {err}")));
                }

                Ok(ToolOutput::ok(format!(
                    "wrote {} bytes to {rel}",
                    args.content.len()
                )))
            })
            .await
            .map_err(|err| OopsError::Internal(format!("write task failed: {err}")))?
        })
    }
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
        let dir = std::env::temp_dir().join(format!("oops-write-{tag}-{nanos}"));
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
    async fn creates_parent_dirs_and_rejects_escape() {
        let (dir, ctx) = make_ctx("nested");

        let out = WriteTool
            .execute(r#"{"path":"a/b/hello.txt","content":"hello"}"#, &ctx)
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(
            fs::read_to_string(dir.join("a/b/hello.txt")).unwrap(),
            "hello"
        );

        let escaped = WriteTool
            .execute(r#"{"path":"../escape.txt","content":"no"}"#, &ctx)
            .await
            .unwrap();
        assert!(escaped.is_error);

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

        let out = WriteTool
            .execute(r#"{"path":"pipe.fifo","content":"hello"}"#, &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("not a regular file"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_write_preserves_permissions_and_cleans_temp_files() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, ctx) = make_ctx("perms");
        let script = dir.join("run.sh");
        fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let out = WriteTool
            .execute(
                r##"{"path":"run.sh","content":"#!/bin/sh\necho new\n"}"##,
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
