use std::fs;

use oops_proto::{OopsError, ToolSpec};
use serde::Deserialize;

use crate::llm::BoxFuture;
use crate::tools::{Tool, ToolContext, ToolOutput, parse_args};

pub struct WriteTool;

#[derive(Deserialize)]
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
            let target = match ctx.workspace.resolve_for_write(&args.path) {
                Ok(p) => p,
                Err(err) => return Ok(ToolOutput::err(err.to_string())),
            };

            if let Some(parent) = target.parent()
                && let Err(err) = fs::create_dir_all(parent)
            {
                return Ok(ToolOutput::err(format!(
                    "failed to create parent directory: {err}"
                )));
            }

            if let Err(err) = fs::write(&target, &args.content) {
                return Ok(ToolOutput::err(format!("failed to write file: {err}")));
            }

            let rel = ctx.workspace.display_relative(&target);
            Ok(ToolOutput::ok(format!(
                "wrote {} bytes to {rel}",
                args.content.len()
            )))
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
}
