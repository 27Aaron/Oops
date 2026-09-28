pub(crate) mod bash;
mod edit;
mod read;
mod search;
mod todo;
pub(crate) mod web;
mod write;

pub(crate) use read::PreparedRead;
pub(crate) use search::PreparedSearch;
pub use search::{list_workspace_files, list_workspace_paths};
pub(crate) use todo::format_todo_outcome;
pub(crate) use web::PreparedWeb;

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use oops_proto::{Config, TodoItem, ToolKind};
use similar::TextDiff;
use tokio::fs;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::workspace::Workspace;

pub(crate) const MAX_FILE_READ_BYTES: u64 = 1024 * 1024;

#[derive(Debug)]
pub(crate) enum BoundedReadError {
    TooLarge,
    Io(std::io::Error),
}

pub(crate) async fn read_file_bytes_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, BoundedReadError> {
    let file = fs::File::open(path).await.map_err(BoundedReadError::Io)?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .await
        .map_err(BoundedReadError::Io)?;
    if buf.len() as u64 > max_bytes {
        return Err(BoundedReadError::TooLarge);
    }
    Ok(buf)
}

pub(crate) async fn read_file_string_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<String, BoundedReadError> {
    let bytes = read_file_bytes_bounded(path, max_bytes).await?;
    String::from_utf8(bytes).map_err(|err| {
        BoundedReadError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, err))
    })
}

pub(crate) fn read_file_bytes_bounded_sync(
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, BoundedReadError> {
    use std::io::Read;

    let file = std::fs::File::open(path).map_err(BoundedReadError::Io)?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(BoundedReadError::Io)?;
    if buf.len() as u64 > max_bytes {
        return Err(BoundedReadError::TooLarge);
    }
    Ok(buf)
}

/// Static tool definition advertised to providers. Order and schemas stay constant for prompt-cache stability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters_schema: &'static str,
}

/// Owned tool definition for session-mounted MCP tools appended deterministically at the tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters_schema: String,
}

static TOOL_CATALOG: &[ToolDefinition] = &[
    ToolDefinition {
        name: "read",
        description: "Read a file inside the workspace with optional 1-based line offset and line limit.",
        parameters_schema: r#"{"type":"object","properties":{"path":{"type":"string","description":"Workspace-relative file path to read."},"offset":{"type":"integer","minimum":1,"description":"Optional 1-based starting line number."},"limit":{"type":"integer","minimum":1,"description":"Optional maximum number of lines to return."}},"required":["path"],"additionalProperties":false}"#,
    },
    ToolDefinition {
        name: "ls",
        description: "List direct entries of a directory inside the workspace.",
        parameters_schema: r#"{"type":"object","properties":{"path":{"type":"string","description":"Optional workspace-relative directory path (defaults to workspace root)."},"include_hidden":{"type":"boolean","description":"Include dotfiles when true (defaults to false)."}},"additionalProperties":false}"#,
    },
    ToolDefinition {
        name: "glob",
        description: "Find workspace files matching a glob pattern (respects .gitignore by default).",
        parameters_schema: r#"{"type":"object","properties":{"pattern":{"type":"string","description":"Glob pattern such as **/*.rs or src/*.toml."},"path":{"type":"string","description":"Optional workspace-relative directory to scope the search."},"include_ignored":{"type":"boolean","description":"Include gitignored and hidden files when true (defaults to false)."}},"required":["pattern"],"additionalProperties":false}"#,
    },
    ToolDefinition {
        name: "grep",
        description: "Search UTF-8 text files inside the workspace using regex or literal matching.",
        parameters_schema: r#"{"type":"object","properties":{"pattern":{"type":"string","description":"Regular expression (or literal text when literal=true) to search for."},"path":{"type":"string","description":"Optional workspace-relative file or directory path to scope the search."},"glob":{"type":"string","description":"Optional file glob filter such as *.rs or crates/**/*.toml."},"case_sensitive":{"type":"boolean","description":"Case-sensitive matching when true (defaults to true)."},"literal":{"type":"boolean","description":"Treat pattern as a literal string instead of a regex (defaults to false)."},"include_ignored":{"type":"boolean","description":"Include gitignored and hidden files when true (defaults to false)."},"context_lines":{"type":"integer","minimum":0,"maximum":10,"description":"Optional number of surrounding context lines before and after each match (only for output_mode=content, defaults to 0)."},"output_mode":{"type":"string","enum":["content","files_with_matches","count"],"description":"Result format: matching lines (content, default), matching file paths only (files_with_matches), or per-file match counts (count)."}},"required":["pattern"],"additionalProperties":false}"#,
    },
    ToolDefinition {
        name: "write",
        description: "Create or overwrite a file inside the workspace.",
        parameters_schema: r#"{"type":"object","properties":{"path":{"type":"string","description":"Workspace-relative file path to write."},"content":{"type":"string","description":"Full UTF-8 file content to write."}},"required":["path","content"],"additionalProperties":false}"#,
    },
    ToolDefinition {
        name: "edit",
        description: "Replace exact text inside an existing workspace file (unique match by default, or all matches when replace_all=true).",
        parameters_schema: r#"{"type":"object","properties":{"path":{"type":"string","description":"Workspace-relative file path to edit."},"old_text":{"type":"string","description":"Exact text snippet to replace."},"new_text":{"type":"string","description":"Replacement text."},"replace_all":{"type":"boolean","description":"Replace all non-overlapping occurrences instead of requiring a unique match (defaults to false)."}},"required":["path","old_text","new_text"],"additionalProperties":false}"#,
    },
    ToolDefinition {
        name: "bash",
        description: "Run a local shell command in the workspace root (foreground or background) or inspect/kill background bash tasks.",
        parameters_schema: r#"{"type":"object","properties":{"command":{"type":"string","description":"Shell command string to execute via bash -c (required unless task_action is set)."},"timeout_ms":{"type":"integer","minimum":1,"description":"Optional execution timeout in milliseconds."},"run_in_background":{"type":"boolean","description":"When true, starts the command asynchronously and returns a task_id immediately."},"unsandboxed":{"type":"boolean","description":"Escape hatch when OS sandbox is enabled: requests explicit user approval to run outside the sandbox."},"task_action":{"type":"string","enum":["list","status","output","kill"],"description":"Inspect or manage session-owned background bash tasks."},"task_id":{"type":"string","description":"Background task identifier returned when run_in_background=true."}},"additionalProperties":false}"#,
    },
    ToolDefinition {
        name: "todo_write",
        description: "Create or replace the structured session task checklist to track multi-step progress.",
        parameters_schema: r#"{"type":"object","properties":{"items":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string","description":"Stable task identifier."},"content":{"type":"string","description":"Short imperative task description."},"status":{"type":"string","enum":["pending","in_progress","completed","blocked"]}},"required":["id","content","status"],"additionalProperties":false}}},"required":["items"],"additionalProperties":false}"#,
    },
    ToolDefinition {
        name: "web_fetch",
        description: "Fetch a public HTTP/HTTPS URL and return cleaned Markdown/text (SSRF-protected, bounded size and timeout).",
        parameters_schema: r#"{"type":"object","properties":{"url":{"type":"string","description":"Public http:// or https:// URL to fetch."},"max_bytes":{"type":"integer","minimum":256,"maximum":49152,"description":"Optional maximum cleaned output bytes."}},"required":["url"],"additionalProperties":false}"#,
    },
    ToolDefinition {
        name: "web_search",
        description: "Search the web via the configured search backend (Brave, Tavily, or SearXNG).",
        parameters_schema: r#"{"type":"object","properties":{"query":{"type":"string","description":"Search query string."},"limit":{"type":"integer","minimum":1,"maximum":10,"description":"Optional maximum number of search results."}},"required":["query"],"additionalProperties":false}"#,
    },
    ToolDefinition {
        name: "subagent",
        description: "Delegate a task to an isolated subagent (`explore` read-only using fast model, or `general`) and return only its concise summary.",
        parameters_schema: r#"{"type":"object","properties":{"role":{"type":"string","enum":["explore","general"],"description":"Subagent role: `explore` (read-only, prefers fast_model) or `general`."},"prompt":{"type":"string","description":"Self-contained task prompt for the subagent."},"model":{"type":"string","description":"Optional model override for this subagent."},"worktree":{"type":"boolean","description":"For `general` role only: run in an isolated temporary git worktree."}},"required":["role","prompt"],"additionalProperties":false}"#,
    },
];

/// Returns the built-in tool definitions in stable order.
#[must_use]
pub fn catalog() -> &'static [ToolDefinition] {
    TOOL_CATALOG
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolOutcome {
    pub(crate) ok: bool,
    pub(crate) output: String,
}

#[derive(Debug, Clone)]
pub(crate) enum ExpectedFileState {
    Missing,
    ExactBytes(Vec<u8>),
    OversizedFingerprint {
        len: u64,
        modified: Option<SystemTime>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedMutation {
    pub(crate) tool: ToolKind,
    pub(crate) summary: String,
    pub(crate) diff_preview: String,
    pub(crate) raw_path: String,
    pub(crate) resolved_target: PathBuf,
    pub(crate) expected_state: ExpectedFileState,
    pub(crate) new_content: String,
    pub(crate) relative_display: String,
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedCommand {
    pub(crate) summary: String,
    pub(crate) command: String,
    pub(crate) timeout: Duration,
    pub(crate) max_output_bytes: usize,
    pub(crate) run_in_background: bool,
    pub(crate) unsandboxed: bool,
    pub(crate) sandbox: oops_proto::SandboxConfig,
    pub(crate) writable_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub(crate) enum PendingAction {
    Read(PreparedRead),
    Search(PreparedSearch),
    Mutation(PreparedMutation),
    Command(PreparedCommand),
    Web(PreparedWeb),
    Subagent(crate::subagent::PreparedSubagent),
    TodoUpdate {
        items: Vec<TodoItem>,
        summary: String,
    },
    BackgroundTaskOp {
        op: crate::bg_tasks::BgTaskOp,
        summary: String,
        target: String,
    },
    Mcp {
        full_name: String,
        arguments_json: String,
        summary: String,
    },
}

impl PendingAction {
    #[must_use]
    pub(crate) fn tool(&self) -> ToolKind {
        match self {
            Self::Read(_) => ToolKind::Read,
            Self::Search(s) => s.tool(),
            Self::Mutation(m) => m.tool,
            Self::Command(_) | Self::BackgroundTaskOp { .. } => ToolKind::Bash,
            Self::Web(w) => w.tool(),
            Self::Subagent(_) => ToolKind::Subagent,
            Self::TodoUpdate { .. } => ToolKind::TodoWrite,
            Self::Mcp { .. } => ToolKind::Mcp,
        }
    }

    #[must_use]
    pub(crate) fn summary(&self) -> &str {
        match self {
            Self::Read(r) => r.summary(),
            Self::Search(s) => s.summary(),
            Self::Mutation(m) => &m.summary,
            Self::Command(c) => &c.summary,
            Self::Web(w) => w.summary(),
            Self::Subagent(s) => &s.summary,
            Self::TodoUpdate { summary, .. } | Self::BackgroundTaskOp { summary, .. } => summary,
            Self::Mcp { summary, .. } => summary,
        }
    }

    #[must_use]
    pub(crate) fn target(&self) -> &str {
        match self {
            Self::Read(r) => r.target_display(),
            Self::Search(s) => s.target_display(),
            Self::Mutation(m) => &m.relative_display,
            Self::Command(c) => &c.command,
            Self::Web(w) => w.target(),
            Self::Subagent(s) => s.role.as_str(),
            Self::TodoUpdate { .. } => "todo_write",
            Self::BackgroundTaskOp { target, .. } => target,
            Self::Mcp { full_name, .. } => full_name,
        }
    }

    #[must_use]
    pub(crate) fn diff_preview(&self) -> Option<String> {
        match self {
            Self::Mutation(m) => Some(m.diff_preview.clone()),
            Self::Read(_)
            | Self::Search(_)
            | Self::Command(_)
            | Self::Web(_)
            | Self::Subagent(_)
            | Self::TodoUpdate { .. }
            | Self::BackgroundTaskOp { .. }
            | Self::Mcp { .. } => None,
        }
    }

    #[must_use]
    pub(crate) fn command(&self) -> Option<String> {
        match self {
            Self::Command(c) => Some(c.command.clone()),
            Self::BackgroundTaskOp { summary, .. } => Some(summary.clone()),
            Self::Read(_)
            | Self::Search(_)
            | Self::Mutation(_)
            | Self::Web(_)
            | Self::Subagent(_)
            | Self::TodoUpdate { .. }
            | Self::Mcp { .. } => None,
        }
    }

    #[must_use]
    pub(crate) fn is_batchable(&self) -> bool {
        match self {
            Self::Read(_) | Self::Search(_) => true,
            Self::Subagent(sub) => {
                sub.role == crate::subagent::SubagentRole::Explore || sub.worktree
            }
            Self::Mutation(_)
            | Self::Command(_)
            | Self::Web(_)
            | Self::TodoUpdate { .. }
            | Self::BackgroundTaskOp { .. }
            | Self::Mcp { .. } => false,
        }
    }
}

pub(crate) enum PreparedCall {
    Immediate {
        tool: ToolKind,
        summary: String,
        outcome: ToolOutcome,
    },
    Action(PendingAction),
}

pub(crate) async fn prepare_tool_call(
    workspace: &Workspace,
    config: &Config,
    mcp_tool_name: Option<&str>,
    name: &str,
    arguments_json: &str,
) -> PreparedCall {
    if let Some(full_name) = mcp_tool_name {
        return PreparedCall::Action(PendingAction::Mcp {
            full_name: full_name.to_string(),
            arguments_json: arguments_json.to_string(),
            summary: format!("mcp: {full_name}"),
        });
    }
    match name {
        "read" => read::prepare(workspace, arguments_json).await,
        "ls" => search::prepare_ls(workspace, arguments_json).await,
        "glob" => search::prepare_glob(workspace, arguments_json).await,
        "grep" => search::prepare_grep(workspace, arguments_json).await,
        "write" => write::prepare(workspace, arguments_json).await,
        "edit" => edit::prepare(workspace, arguments_json).await,
        "bash" => bash::prepare(
            arguments_json,
            Duration::from_secs(config.bash_timeout_secs),
            config.bash_max_output_bytes,
            config.sandbox.clone(),
            workspace.allowed_roots(),
        ),
        "todo_write" => todo::prepare(arguments_json),
        "web_fetch" => web::prepare_fetch(arguments_json),
        "web_search" => web::prepare_search(arguments_json, config.web_search.clone()),
        "subagent" => crate::subagent::prepare(arguments_json),
        other => PreparedCall::Immediate {
            tool: ToolKind::Unknown,
            summary: format!("unknown tool `{other}`"),
            outcome: ToolOutcome {
                ok: false,
                output: format!("unknown or unavailable tool `{other}`"),
            },
        },
    }
}

pub(crate) async fn apply_mutation(
    workspace: &Workspace,
    mutation: &PreparedMutation,
) -> ToolOutcome {
    let action_name = match mutation.tool {
        ToolKind::Write => "write",
        ToolKind::Edit => "edit",
        _ => "mutation",
    };

    let resolved = match mutation.tool {
        ToolKind::Edit => workspace.resolve_existing_file(&mutation.raw_path).await,
        _ => workspace.resolve_write_target(&mutation.raw_path).await,
    };
    let resolved = match resolved {
        Ok(path) => path,
        Err(err) => {
            return ToolOutcome {
                ok: false,
                output: err,
            };
        }
    };

    if resolved != mutation.resolved_target {
        return ToolOutcome {
            ok: false,
            output: format!(
                "file `{}` changed target on disk while awaiting approval; re-read and retry {action_name}",
                mutation.relative_display
            ),
        };
    }

    if let Err(output) = verify_expected_file_state(
        &resolved,
        &mutation.expected_state,
        &mutation.relative_display,
        action_name,
    )
    .await
    {
        return ToolOutcome { ok: false, output };
    }

    let create_parents = mutation.tool == ToolKind::Write;
    match workspace
        .write_verified_target(&resolved, create_parents, &mutation.new_content)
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

async fn verify_expected_file_state(
    resolved: &std::path::Path,
    expected: &ExpectedFileState,
    relative_display: &str,
    action_name: &str,
) -> Result<(), String> {
    match expected {
        ExpectedFileState::Missing => match fs::symlink_metadata(resolved).await {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Ok(_) => Err(format!(
                "file `{relative_display}` changed on disk while awaiting approval; re-read and retry {action_name}"
            )),
            Err(err) => Err(format!("failed to inspect `{relative_display}`: {err}")),
        },
        ExpectedFileState::ExactBytes(expected_bytes) => {
            let meta = fs::metadata(resolved)
                .await
                .map_err(|err| format!("failed to inspect `{relative_display}`: {err}"))?;
            if meta.len() > MAX_FILE_READ_BYTES {
                return Err(format!(
                    "file `{relative_display}` ({} bytes) exceeds maximum {action_name} limit ({MAX_FILE_READ_BYTES} bytes)",
                    meta.len()
                ));
            }
            let current = match read_file_bytes_bounded(resolved, MAX_FILE_READ_BYTES).await {
                Ok(bytes) => bytes,
                Err(BoundedReadError::TooLarge) => {
                    return Err(format!(
                        "file `{relative_display}` exceeds maximum {action_name} limit ({MAX_FILE_READ_BYTES} bytes)"
                    ));
                }
                Err(BoundedReadError::Io(err)) => {
                    return Err(format!(
                        "failed to re-read `{relative_display}` before applying {action_name}: {err}"
                    ));
                }
            };
            if current != *expected_bytes {
                return Err(format!(
                    "file `{relative_display}` changed on disk while awaiting approval; re-read and retry {action_name}"
                ));
            }
            Ok(())
        }
        ExpectedFileState::OversizedFingerprint { len, modified } => {
            let meta = fs::metadata(resolved)
                .await
                .map_err(|err| format!("failed to inspect `{relative_display}`: {err}"))?;
            if meta.len() != *len || meta.modified().ok() != *modified {
                return Err(format!(
                    "file `{relative_display}` changed on disk while awaiting approval; re-read and retry {action_name}"
                ));
            }
            Ok(())
        }
    }
}

pub(crate) fn prepare_local_shell_command(
    command: &str,
    default_timeout: Duration,
    max_output_bytes: usize,
) -> PreparedCommand {
    bash::prepare_local_shell(command, default_timeout, max_output_bytes)
}

pub(crate) async fn execute_command(
    workspace_root: PathBuf,
    command: PreparedCommand,
    output_tx: mpsc::Sender<String>,
    cancel: CancellationToken,
) -> ToolOutcome {
    bash::execute(workspace_root, command, output_tx, cancel).await
}

pub(crate) async fn execute_read(task: PreparedRead, cancel: CancellationToken) -> ToolOutcome {
    read::execute(task, cancel).await
}

pub(crate) async fn execute_search(
    workspace_root: PathBuf,
    allowed_roots: Vec<PathBuf>,
    task: PreparedSearch,
    cancel: CancellationToken,
) -> ToolOutcome {
    search::execute(workspace_root, allowed_roots, task, cancel).await
}

pub(crate) async fn render_unified_diff_async(
    relative_path: String,
    old: String,
    new: String,
) -> String {
    tokio::task::spawn_blocking(move || render_unified_diff(&relative_path, &old, &new))
        .await
        .unwrap_or_else(|_| "(diff preview unavailable)".to_string())
}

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

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn bounded_file_reads_enforce_stream_cap_beyond_metadata() {
        let dir = TempDir::new().expect("temp dir");
        let exact = dir.path().join("exact.txt");
        let over = dir.path().join("over.txt");
        std::fs::write(&exact, "0123456789abcdef").expect("write exact");
        std::fs::write(&over, "0123456789abcdefX").expect("write over");

        assert_eq!(
            read_file_bytes_bounded(&exact, 16)
                .await
                .expect("exact bytes"),
            b"0123456789abcdef"
        );
        assert_eq!(
            read_file_string_bounded(&exact, 16)
                .await
                .expect("exact str"),
            "0123456789abcdef"
        );
        assert_eq!(
            read_file_bytes_bounded_sync(&exact, 16).expect("exact sync"),
            b"0123456789abcdef"
        );

        assert!(matches!(
            read_file_bytes_bounded(&over, 16).await,
            Err(BoundedReadError::TooLarge)
        ));
        assert!(matches!(
            read_file_string_bounded(&over, 16).await,
            Err(BoundedReadError::TooLarge)
        ));
        assert!(matches!(
            read_file_bytes_bounded_sync(&over, 16),
            Err(BoundedReadError::TooLarge)
        ));

        #[cfg(unix)]
        {
            // `/dev/zero` reports st_size == 0 yet streams indefinitely; take(cap + 1) must reject immediately.
            let dev_zero = Path::new("/dev/zero");
            assert!(matches!(
                read_file_bytes_bounded(dev_zero, 1024).await,
                Err(BoundedReadError::TooLarge)
            ));
            assert!(matches!(
                read_file_bytes_bounded_sync(dev_zero, 1024),
                Err(BoundedReadError::TooLarge)
            ));
        }
    }
}
