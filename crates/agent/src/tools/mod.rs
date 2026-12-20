mod bash;
mod edit;
mod read;
mod write;

use std::path::PathBuf;
use std::time::Duration;

use oops_proto::{Config, ToolKind};
use similar::TextDiff;
use tokio_util::sync::CancellationToken;

use crate::workspace::Workspace;

/// Static tool contract advertised to model providers.
///
/// The catalog order and schemas stay constant across a session to maximize prompt/KV cache reuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolDefinition {
    /// Stable tool name exposed to the model.
    pub name: &'static str,
    /// Concise tool description.
    pub description: &'static str,
    /// Static JSON Schema string describing tool arguments.
    pub parameters_schema: &'static str,
}

static TOOL_CATALOG: &[ToolDefinition] = &[
    ToolDefinition {
        name: "read",
        description: "Read a file inside the workspace with optional 1-based line offset and line limit.",
        parameters_schema: r#"{"type":"object","properties":{"path":{"type":"string","description":"Workspace-relative file path to read."},"offset":{"type":"integer","minimum":1,"description":"Optional 1-based starting line number."},"limit":{"type":"integer","minimum":1,"description":"Optional maximum number of lines to return."}},"required":["path"],"additionalProperties":false}"#,
    },
    ToolDefinition {
        name: "write",
        description: "Create or overwrite a file inside the workspace.",
        parameters_schema: r#"{"type":"object","properties":{"path":{"type":"string","description":"Workspace-relative file path to write."},"content":{"type":"string","description":"Full UTF-8 file content to write."}},"required":["path","content"],"additionalProperties":false}"#,
    },
    ToolDefinition {
        name: "edit",
        description: "Replace one exact text occurrence inside an existing workspace file.",
        parameters_schema: r#"{"type":"object","properties":{"path":{"type":"string","description":"Workspace-relative file path to edit."},"old_text":{"type":"string","description":"Exact text snippet to replace (must match uniquely)."},"new_text":{"type":"string","description":"Replacement text."}},"required":["path","old_text","new_text"],"additionalProperties":false}"#,
    },
    ToolDefinition {
        name: "bash",
        description: "Run a local shell command in the workspace root with timeout and output limits.",
        parameters_schema: r#"{"type":"object","properties":{"command":{"type":"string","description":"Shell command string to execute via bash -c."},"timeout_ms":{"type":"integer","minimum":1,"description":"Optional execution timeout in milliseconds."}},"required":["command"],"additionalProperties":false}"#,
    },
];

/// Returns the static, deterministically ordered built-in tool catalog.
#[must_use]
pub fn catalog() -> &'static [ToolDefinition] {
    TOOL_CATALOG
}

/// Maps a tool name string to its typed [`ToolKind`], if recognized.
#[must_use]
pub(crate) fn parse_tool_kind(name: &str) -> Option<ToolKind> {
    match name {
        "read" => Some(ToolKind::Read),
        "write" => Some(ToolKind::Write),
        "edit" => Some(ToolKind::Edit),
        "bash" => Some(ToolKind::Bash),
        _ => None,
    }
}

/// Bounded execution outcome of a single tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolOutcome {
    pub(crate) ok: bool,
    pub(crate) output: String,
}

/// Validated file mutation ready for approval preview and disk application.
#[derive(Debug, Clone)]
pub(crate) struct PreparedMutation {
    pub(crate) tool: ToolKind,
    pub(crate) summary: String,
    pub(crate) diff_preview: String,
    pub(crate) target_path: PathBuf,
    pub(crate) new_content: String,
    pub(crate) relative_display: String,
}

/// Validated `bash` command ready for approval and bounded execution.
#[derive(Debug, Clone)]
pub(crate) struct PreparedCommand {
    pub(crate) summary: String,
    pub(crate) command: String,
    pub(crate) timeout: Duration,
    pub(crate) max_output_bytes: usize,
}

/// Approved gated action waiting for execution.
#[derive(Debug, Clone)]
pub(crate) enum PendingAction {
    /// File mutation to write to disk.
    Mutation(PreparedMutation),
    /// Shell command to execute in the workspace root.
    Command(PreparedCommand),
}

impl PendingAction {
    #[must_use]
    pub(crate) fn tool(&self) -> ToolKind {
        match self {
            Self::Mutation(m) => m.tool,
            Self::Command(_) => ToolKind::Bash,
        }
    }

    #[must_use]
    pub(crate) fn summary(&self) -> &str {
        match self {
            Self::Mutation(m) => &m.summary,
            Self::Command(c) => &c.summary,
        }
    }

    #[must_use]
    pub(crate) fn diff_preview(&self) -> Option<String> {
        match self {
            Self::Mutation(m) => Some(m.diff_preview.clone()),
            Self::Command(_) => None,
        }
    }
}

/// Result of preparing a model tool call before admission and side effects.
pub(crate) enum PreparedTool {
    /// Already resolved without requiring approval (e.g. `read` or validation error).
    Immediate {
        tool: ToolKind,
        summary: String,
        outcome: ToolOutcome,
    },
    /// File mutation validated against the workspace with a precomputed diff preview.
    Mutation(PreparedMutation),
    /// Shell command validated and ready for approval and bounded execution.
    Command(PreparedCommand),
}

/// Validates and prepares a tool invocation against `workspace` without mutating disk yet.
pub(crate) async fn prepare_tool_call(
    workspace: &Workspace,
    config: &Config,
    name: &str,
    arguments_json: &str,
) -> PreparedTool {
    match name {
        "read" => read::execute(workspace, arguments_json).await,
        "write" => write::prepare(workspace, arguments_json).await,
        "edit" => edit::prepare(workspace, arguments_json).await,
        "bash" => bash::prepare(
            arguments_json,
            Duration::from_secs(config.bash_timeout_secs),
            config.bash_max_output_bytes,
        ),
        other => PreparedTool::Immediate {
            tool: parse_tool_kind(other).unwrap_or(ToolKind::Read),
            summary: format!("unknown tool `{other}`"),
            outcome: ToolOutcome {
                ok: false,
                output: format!("unknown or unavailable tool `{other}`"),
            },
        },
    }
}

/// Applies an approved [`PreparedMutation`] to disk within `workspace`.
pub(crate) async fn apply_mutation(
    workspace: &Workspace,
    mutation: &PreparedMutation,
) -> ToolOutcome {
    match workspace
        .write_file(&mutation.target_path, &mutation.new_content)
        .await
    {
        Ok(()) => ToolOutcome {
            ok: true,
            output: format!(
                "{} {} ({} bytes)",
                match mutation.tool {
                    ToolKind::Write => "wrote",
                    ToolKind::Edit => "edited",
                    _ => "updated",
                },
                mutation.relative_display,
                mutation.new_content.len()
            ),
        },
        Err(err) => ToolOutcome {
            ok: false,
            output: err,
        },
    }
}

/// Executes an approved [`PreparedCommand`] inside `workspace_root` with timeout and cancellation.
pub(crate) async fn execute_command(
    workspace_root: PathBuf,
    command: PreparedCommand,
    cancel: CancellationToken,
) -> ToolOutcome {
    bash::execute(workspace_root, command, cancel).await
}

/// Computes a concise unified diff preview bounded to prevent oversized approval payloads.
pub(crate) fn render_unified_diff(relative_path: &str, old: &str, new: &str) -> String {
    const MAX_DIFF_BYTES: usize = 16 * 1024;
    let diff = TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{relative_path}"), &format!("b/{relative_path}"))
        .to_string();

    if diff.is_empty() {
        return "(no changes)".to_string();
    }
    if diff.len() <= MAX_DIFF_BYTES {
        return diff;
    }

    let mut cut = MAX_DIFF_BYTES;
    while cut > 0 && !diff.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n... [diff truncated at {} bytes]",
        &diff[..cut],
        MAX_DIFF_BYTES
    )
}
