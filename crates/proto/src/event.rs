use serde::{Deserialize, Serialize};

use crate::{
    PermissionMode, PermissionRules, ProviderKind, ReasoningEffort, RewindScope, SessionId,
    ToolCallId, TurnId,
};

/// Normalized token and prompt-cache counts for a model step or session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenUsage {
    /// Total input tokens, including cached read and write tokens.
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl TokenUsage {
    /// Adds `other` into `self` with saturation.
    pub fn accumulate(&mut self, other: Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
    }

    /// Combined input and output tokens representing context occupancy for a step.
    #[must_use]
    pub fn context_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.cache_read_tokens == 0
            && self.cache_write_tokens == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: TodoStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Ls,
    Glob,
    Grep,
    Write,
    Edit,
    Bash,
    TodoWrite,
    WebFetch,
    WebSearch,
    Subagent,
    Mcp,
    Unknown,
}

impl ToolKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Ls => "ls",
            Self::Glob => "glob",
            Self::Grep => "grep",
            Self::Write => "write",
            Self::Edit => "edit",
            Self::Bash => "bash",
            Self::TodoWrite => "todo_write",
            Self::WebFetch => "web_fetch",
            Self::WebSearch => "web_search",
            Self::Subagent => "subagent",
            Self::Mcp => "mcp",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a canonical built-in or `"mcp"` tool name (case-insensitive).
    #[must_use]
    pub fn parse_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read" => Some(Self::Read),
            "ls" => Some(Self::Ls),
            "glob" => Some(Self::Glob),
            "grep" => Some(Self::Grep),
            "write" => Some(Self::Write),
            "edit" => Some(Self::Edit),
            "bash" => Some(Self::Bash),
            "todo_write" => Some(Self::TodoWrite),
            "web_fetch" => Some(Self::WebFetch),
            "web_search" => Some(Self::WebSearch),
            "subagent" => Some(Self::Subagent),
            "mcp" => Some(Self::Mcp),
            _ => None,
        }
    }
}

/// Summary of a single turn checkpoint available for `/rewind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointSummary {
    pub turn_id: TurnId,
    /// 1-based completed turn index within the session.
    pub turn_index: usize,
    pub prompt_preview: String,
    /// Workspace-relative files modified during or after this turn that would be affected.
    #[serde(default)]
    pub modified_files_after: Vec<String>,
    /// True if any `bash` tool executed after this checkpoint (whose side effects cannot be auto-reverted).
    #[serde(default)]
    pub had_bash_after: bool,
}

/// Structured failure category reported by [`Event::TurnFailed`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnFailureKind {
    Cancelled,
    MaxStepsExceeded,
    Provider,
    #[default]
    Other,
}

/// Interactive permission prompt emitted before a gated tool runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRequest {
    pub tool_call_id: ToolCallId,
    pub tool: ToolKind,
    pub summary: String,
    /// Unified diff preview for file mutations.
    #[serde(default)]
    pub diff_preview: Option<String>,
    /// Full, untruncated command string for shell execution approvals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// Replayed transcript entry emitted when resuming a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HistoryItem {
    User {
        content: String,
    },
    Thinking {
        content: String,
    },
    Assistant {
        content: String,
    },
    Tool {
        tool_call_id: ToolCallId,
        tool: ToolKind,
        summary: String,
        ok: bool,
        output: String,
    },
    Compacted {
        summary: String,
    },
    LocalShell {
        command: String,
        ok: bool,
        output: String,
    },
}

/// Notifications emitted from `oops-agent` to a frontend surface.
///
/// Failure and rejection reasons are sanitized to omit secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    /// Emitted once the session actor is ready to accept commands.
    SessionStarted {
        session_id: SessionId,
    },
    /// Emitted immediately after `SessionStarted` when resuming a session with completed turns.
    SessionHistory {
        items: Vec<HistoryItem>,
    },
    /// Emitted during session resume when the journal contains previously recorded token usage.
    SessionUsageRestored {
        session_usage: TokenUsage,
    },
    TurnStarted {
        turn_id: TurnId,
    },
    TextDelta {
        turn_id: TurnId,
        delta: String,
    },
    ThinkingDelta {
        turn_id: TurnId,
        delta: String,
    },
    /// Ephemeral notice emitted before sleeping for a pre-stream retry.
    RetryScheduled {
        turn_id: TurnId,
        /// 1-based retry attempt number.
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        reason: String,
    },
    ToolCallStarted {
        turn_id: TurnId,
        tool_call_id: ToolCallId,
        tool: ToolKind,
        summary: String,
    },
    /// Ephemeral live output streamed while a tool is running.
    ToolOutputDelta {
        turn_id: TurnId,
        tool_call_id: ToolCallId,
        delta: String,
    },
    ToolCallCompleted {
        turn_id: TurnId,
        tool_call_id: ToolCallId,
        tool: ToolKind,
        ok: bool,
        output: String,
    },
    ApprovalRequested {
        turn_id: TurnId,
        request: ApprovalRequest,
    },
    /// Usage for the latest model step (`step_usage`) and cumulative session (`session_usage`).
    UsageUpdated {
        turn_id: TurnId,
        step_usage: TokenUsage,
        session_usage: TokenUsage,
    },
    TurnCompleted {
        turn_id: TurnId,
        /// `true` when automatic context compaction immediately follows this turn.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        auto_compacting: bool,
    },
    TurnFailed {
        turn_id: TurnId,
        #[serde(default)]
        kind: TurnFailureKind,
        reason: String,
    },
    /// Emitted when a command is rejected without affecting any active turn.
    CommandRejected {
        reason: String,
    },
    /// Emitted after provider, model, or reasoning effort changes are durably persisted.
    ConfigUpdated {
        provider: ProviderKind,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<ReasoningEffort>,
    },
    /// Emitted when the active runtime permission admission mode changes.
    PermissionModeUpdated {
        mode: PermissionMode,
    },
    /// Emitted after active permission rules are updated in the live session and persisted to disk.
    PermissionRulesUpdated {
        rules: PermissionRules,
    },
    /// Emitted when manual (`auto: false`) or automatic (`auto: true`) context compaction begins.
    ContextCompactionStarted {
        auto: bool,
    },
    /// Emitted after earlier turns are durably compacted into `summary`.
    ContextCompacted {
        summary: String,
    },
    /// Emitted when an in-flight context compaction fails or is cancelled.
    ContextCompactionFailed {
        reason: String,
        auto: bool,
    },
    /// Emitted when a user-initiated local shell command starts running.
    LocalShellStarted {
        command: String,
    },
    /// Ephemeral live output chunk streamed while a local shell command is running.
    LocalShellOutputDelta {
        delta: String,
    },
    /// Emitted after a local shell command completes and is durably persisted to the journal.
    LocalShellCompleted {
        command: String,
        ok: bool,
        output: String,
    },
    /// Emitted after a `/rewind` operation completes (and journal entry is flushed when conversation changed).
    SessionRewound {
        target_turn_id: TurnId,
        scope: RewindScope,
        #[serde(default)]
        restored_files: Vec<String>,
        #[serde(default)]
        removed_files: Vec<String>,
        #[serde(default)]
        bash_side_effect_warning: bool,
        #[serde(default)]
        history_items: Vec<HistoryItem>,
    },
    /// Emitted after the structured session task list is durably persisted to the journal.
    TodoListUpdated {
        items: Vec<TodoItem>,
    },
    /// Emitted when a background `bash` task finishes or is terminated.
    BackgroundTaskCompleted {
        task_id: String,
        command: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        output_tail: String,
    },
    /// Emitted in response to a user-initiated `Command::BackgroundTaskAction`.
    BackgroundTaskReport {
        message: String,
    },
    /// Ephemeral informational or warning notice from the runtime (hooks, extensions, sandbox).
    Notice {
        message: String,
    },
    /// Emitted when a delegated subagent starts or finishes.
    SubagentStatus {
        child_session_id: SessionId,
        role: String,
        summary: String,
        done: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_uses_explicit_snake_case_type_tag() {
        let turn_id = TurnId::parse("turn-1").expect("valid turn id");
        let event = Event::ApprovalRequested {
            turn_id,
            request: ApprovalRequest {
                tool_call_id: ToolCallId::parse("call-1").expect("valid tool call id"),
                tool: ToolKind::Edit,
                summary: "edit src/main.rs".to_string(),
                diff_preview: Some("--- a/src/main.rs\n+++ b/src/main.rs\n".to_string()),
                command: None,
            },
        };

        let json = serde_json::to_string(&event).expect("serialize event");
        assert!(json.contains("\"type\":\"approval_requested\""));
        assert!(json.contains("\"tool\":\"edit\""));
        assert!(json.contains("\"diff_preview\""));
        assert!(!json.contains("\"command\""));

        let decoded: Event = serde_json::from_str(&json).expect("deserialize event");
        assert_eq!(decoded, event);

        let rejected = Event::CommandRejected {
            reason: "another turn is already in progress".to_string(),
        };
        let rejected_json = serde_json::to_string(&rejected).expect("serialize rejected");
        assert!(rejected_json.contains("\"type\":\"command_rejected\""));
        let decoded_rejected: Event =
            serde_json::from_str(&rejected_json).expect("deserialize rejected");
        assert_eq!(decoded_rejected, rejected);

        let history = Event::SessionHistory {
            items: vec![
                HistoryItem::User {
                    content: "hi".to_string(),
                },
                HistoryItem::Tool {
                    tool_call_id: ToolCallId::parse("call-h").expect("id"),
                    tool: ToolKind::Read,
                    summary: "read".to_string(),
                    ok: true,
                    output: "1| ok".to_string(),
                },
                HistoryItem::Assistant {
                    content: "done".to_string(),
                },
            ],
        };
        let history_json = serde_json::to_string(&history).expect("serialize history");
        assert!(history_json.contains("\"type\":\"session_history\""));
        let decoded_history: Event =
            serde_json::from_str(&history_json).expect("deserialize history");
        assert_eq!(decoded_history, history);
    }

    #[test]
    fn approval_request_roundtrips_multiline_command_and_defaults_when_omitted() {
        let full_cmd = "set -euo pipefail\nprintf 'line-one\\n'\n\techo 'padding-0123456789-abcdefghijklmnopqrstuvwxyz-0123456789'\necho 'FINAL_TAIL_MARKER'";
        let event = Event::ApprovalRequested {
            turn_id: TurnId::parse("turn-bash").expect("turn id"),
            request: ApprovalRequest {
                tool_call_id: ToolCallId::parse("call-bash").expect("call id"),
                tool: ToolKind::Bash,
                summary: "bash: set -euo pipefail ; printf 'line-one\\n' ; echo 'padding-0123456789-abc..."
                    .to_string(),
                diff_preview: None,
                command: Some(full_cmd.to_string()),
            },
        };

        let json = serde_json::to_string(&event).expect("serialize bash approval");
        assert!(json.contains("\"command\""));
        assert!(json.contains("FINAL_TAIL_MARKER"));

        let decoded: Event = serde_json::from_str(&json).expect("deserialize bash approval");
        assert_eq!(decoded, event);

        // Legacy payloads omitting `command` still deserialize cleanly.
        let legacy = r#"{"type":"approval_requested","turn_id":"t1","request":{"tool_call_id":"c1","tool":"bash","summary":"bash: ls","diff_preview":null}}"#;
        let legacy_event: Event = serde_json::from_str(legacy).expect("deserialize legacy");
        match legacy_event {
            Event::ApprovalRequested { request, .. } => {
                assert_eq!(request.command, None);
                assert_eq!(request.summary, "bash: ls");
            }
            other => panic!("expected ApprovalRequested, got {other:?}"),
        }
    }

    #[test]
    fn compaction_lifecycle_events_and_turn_completed_flag_round_trip() {
        let turn_id = TurnId::parse("turn-auto").expect("turn id");
        let plain = Event::TurnCompleted {
            turn_id: turn_id.clone(),
            auto_compacting: false,
        };
        let plain_json = serde_json::to_string(&plain).expect("serialize plain turn completed");
        assert!(!plain_json.contains("auto_compacting"));
        let decoded_plain: Event = serde_json::from_str(&plain_json).expect("deserialize plain");
        assert_eq!(decoded_plain, plain);

        let auto = Event::TurnCompleted {
            turn_id,
            auto_compacting: true,
        };
        let auto_json = serde_json::to_string(&auto).expect("serialize auto turn completed");
        assert!(auto_json.contains("\"auto_compacting\":true"));
        assert_eq!(
            serde_json::from_str::<Event>(&auto_json).expect("deserialize auto"),
            auto
        );

        let started = Event::ContextCompactionStarted { auto: true };
        let started_json = serde_json::to_string(&started).expect("serialize started");
        assert!(started_json.contains("\"type\":\"context_compaction_started\""));
        assert_eq!(
            serde_json::from_str::<Event>(&started_json).expect("deserialize started"),
            started
        );

        let failed = Event::ContextCompactionFailed {
            reason: "upstream timeout".to_string(),
            auto: true,
        };
        let failed_json = serde_json::to_string(&failed).expect("serialize failed");
        assert!(failed_json.contains("\"type\":\"context_compaction_failed\""));
        assert_eq!(
            serde_json::from_str::<Event>(&failed_json).expect("deserialize failed"),
            failed
        );

        let shell_started = Event::LocalShellStarted {
            command: "cargo check".to_string(),
        };
        let shell_delta = Event::LocalShellOutputDelta {
            delta: "Checking...\n".to_string(),
        };
        let shell_done = Event::LocalShellCompleted {
            command: "cargo check".to_string(),
            ok: true,
            output: "exit_code: 0".to_string(),
        };
        for ev in [shell_started, shell_delta, shell_done] {
            let encoded = serde_json::to_string(&ev).expect("serialize local shell event");
            let decoded: Event = serde_json::from_str(&encoded).expect("deserialize local shell");
            assert_eq!(decoded, ev);
        }

        let shell_history = Event::SessionHistory {
            items: vec![HistoryItem::LocalShell {
                command: "ls".to_string(),
                ok: true,
                output: "exit_code: 0".to_string(),
            }],
        };
        let sh_json = serde_json::to_string(&shell_history).expect("serialize shell history");
        assert!(sh_json.contains("\"type\":\"local_shell\""));
        assert_eq!(
            serde_json::from_str::<Event>(&sh_json).expect("deserialize shell history"),
            shell_history
        );
    }

    #[test]
    fn event_deserialization_rejects_unknown_fields() {
        let raw = r#"{"type":"turn_started","turn_id":"t1","unexpected":true}"#;
        assert!(serde_json::from_str::<Event>(raw).is_err());
    }
}
