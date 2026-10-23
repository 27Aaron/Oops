mod bash;
mod edit;
mod read;
mod search;
mod write;

use std::sync::Arc;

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

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>>;
}

/// 按固定注册顺序维护工具，保证整场会话发送给 LLM 的工具列表顺序稳定以命中 Prompt Cache。
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new(tools: Vec<Arc<dyn Tool>>) -> Self {
        Self { tools }
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|t| t.spec()).collect()
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.spec().name == name)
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
