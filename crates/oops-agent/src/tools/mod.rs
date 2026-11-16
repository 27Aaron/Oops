mod bash;
mod edit;
mod read;
mod search;
mod write;

use std::collections::HashSet;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use oops_proto::{OopsError, ToolSpec};
use tokio_util::sync::CancellationToken;

use crate::llm::BoxFuture;
use crate::workspace::WorkspaceRoot;

pub use bash::BashTool;
pub use edit::EditTool;
pub use read::ReadTool;
pub use search::{GlobTool, GrepTool};
pub use write::WriteTool;

#[derive(Debug, Clone)]
pub struct ToolContext {
    pub workspace: WorkspaceRoot,
    pub cancel: CancellationToken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
        }
    }

    pub fn err(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
        }
    }
}

pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    fn is_read_only(&self) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>>;
}

/// 按固定顺序维护工具列表，保持 Prompt Cache 稳定。
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new(tools: Vec<Arc<dyn Tool>>) -> Self {
        let mut seen = HashSet::with_capacity(tools.len());
        let mut unique = Vec::with_capacity(tools.len());
        for tool in tools {
            let name = tool.spec().name;
            if seen.insert(name) {
                unique.push(tool);
            }
        }
        Self { tools: unique }
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|t| t.spec()).collect()
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.spec().name == name)
    }

    pub fn is_read_only(&self, name: &str) -> bool {
        self.get(name).is_some_and(|t| t.is_read_only())
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

pub fn default_tools() -> ToolRegistry {
    ToolRegistry::new(vec![
        Arc::new(ReadTool),
        Arc::new(WriteTool),
        Arc::new(EditTool),
        Arc::new(BashTool),
        Arc::new(GlobTool),
        Arc::new(GrepTool),
    ])
}

pub fn is_read_only_tool(name: &str) -> bool {
    matches!(name, "read" | "glob" | "grep")
}

pub(crate) fn parse_args<T: for<'de> serde::Deserialize<'de>>(
    input_json: &str,
) -> Result<T, ToolOutput> {
    serde_json::from_str(input_json)
        .map_err(|err| ToolOutput::err(format!("invalid arguments: {err}")))
}

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 通过同父目录唯一临时文件 + 保留权限 + sync_all + 原子 rename 写入，避免原地截断损坏与跟随目标 symlink。
pub(crate) fn atomic_write_file(target: &Path, data: &[u8]) -> std::io::Result<()> {
    let existing_perms = match fs::symlink_metadata(target) {
        Ok(meta) if meta.is_dir() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::IsADirectory,
                "target is a directory",
            ));
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "target is not a regular file",
            ));
        }
        Ok(meta) => Some(meta.permissions()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };

    let parent = target.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "target has no parent")
    })?;

    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut created = None;
    for _ in 0..64 {
        let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".oops-tmp-{pid}-{nanos}-{seq}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                created = Some((file, candidate));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    let (mut file, tmp_path) = created.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate unique temporary file",
        )
    })?;

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(data)?;
        if let Some(perms) = existing_perms {
            file.set_permissions(perms)?;
        }
        file.sync_all()?;
        Ok(())
    })();

    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn all_default_tools_reject_unknown_argument_fields() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("oops-tools-args-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let ctx = ToolContext {
            workspace: WorkspaceRoot::new(&dir).unwrap(),
            cancel: CancellationToken::new(),
        };

        let cases: &[(&str, &str)] = &[
            ("read", r#"{"path":"a.txt","unexpected":1}"#),
            ("write", r#"{"path":"a.txt","content":"hi","unexpected":1}"#),
            (
                "edit",
                r#"{"path":"a.txt","old_string":"a","new_string":"b","unexpected":1}"#,
            ),
            ("glob", r#"{"pattern":"*.rs","unexpected":1}"#),
            ("grep", r#"{"pattern":"foo","unexpected":1}"#),
            ("bash", r#"{"command":"echo hi","unexpected":1}"#),
        ];

        let registry = default_tools();
        for (name, json) in cases {
            let tool = registry.get(name).expect("default tool missing");
            let out = tool.execute(json, &ctx).await.unwrap();
            assert!(out.is_error, "{name} should reject unknown field");
            assert!(
                out.content.contains("unknown field"),
                "{name} unexpected error: {}",
                out.content
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_deduplicates_duplicate_tool_names_preserving_order() {
        let registry = ToolRegistry::new(vec![
            Arc::new(ReadTool),
            Arc::new(WriteTool),
            Arc::new(ReadTool),
            Arc::new(GlobTool),
            Arc::new(WriteTool),
        ]);
        let names: Vec<String> = registry.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["read", "write", "glob"]);
    }

    #[test]
    fn read_only_trait_matches_default_tools_and_helper() {
        let registry = default_tools();
        for spec in registry.specs() {
            assert_eq!(
                registry.is_read_only(&spec.name),
                is_read_only_tool(&spec.name),
                "mismatch for tool {}",
                spec.name
            );
        }
        assert!(registry.is_read_only("read"));
        assert!(registry.is_read_only("glob"));
        assert!(registry.is_read_only("grep"));
        assert!(!registry.is_read_only("write"));
        assert!(!registry.is_read_only("edit"));
        assert!(!registry.is_read_only("bash"));
    }
}
