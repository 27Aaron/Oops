use serde::{Deserialize, Serialize};

use crate::{ProviderKind, SessionId, ToolCallId, TurnId};

/// Normalized token consumption and prompt-cache statistics for a model step or session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenUsage {
    /// Total prompt/input tokens processed (including cached read/write input tokens).
    #[serde(default)]
    pub input_tokens: u64,
    /// Completion/output tokens generated.
    #[serde(default)]
    pub output_tokens: u64,
    /// Input tokens served from prompt/KV cache hits.
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Input tokens written into prompt/KV cache (when reported by the provider).
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl TokenUsage {
    /// Adds another step's token counters into this cumulative total.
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

    /// Returns combined input and output tokens representing context occupancy for a step.
    #[must_use]
    pub fn context_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Returns `true` when all counters are zero.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.cache_read_tokens == 0
            && self.cache_write_tokens == 0
    }
}

/// Built-in tool kinds exposed by Oops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Read file contents within the workspace boundary.
    Read,
    /// List direct entries of a directory within the workspace boundary.
    Ls,
    /// Find files matching a glob pattern within the workspace boundary.
    Glob,
    /// Search file contents with regex or literal matching inside the workspace.
    Grep,
    /// Create or overwrite a file within the workspace boundary.
    Write,
    /// Apply a targeted text edit to a file within the workspace boundary.
    Edit,
    /// Execute a local shell command with timeout and output limits.
    Bash,
    /// Unrecognized tool name requested by a model.
    Unknown,
}

/// Interactive permission prompt emitted before executing a gated tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRequest {
    /// Identifier of the pending tool call.
    pub tool_call_id: ToolCallId,
    /// Tool requesting permission.
    pub tool: ToolKind,
    /// Human-readable summary of the requested action.
    pub summary: String,
    /// Optional unified diff preview for file mutations.
    #[serde(default)]
    pub diff_preview: Option<String>,
}

/// Replayed transcript entry emitted when resuming an existing session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HistoryItem {
    /// Prior user prompt from a completed turn.
    User {
        /// Prompt text submitted by the user.
        content: String,
    },
    /// Prior assistant reasoning/thinking block from a completed turn.
    Thinking {
        /// Accumulated reasoning text produced in that step.
        content: String,
    },
    /// Prior assistant text output from a completed turn.
    Assistant {
        /// Assistant text produced in that step.
        content: String,
    },
    /// Prior tool invocation recorded in a completed turn.
    Tool {
        /// Identifier of the tool invocation.
        tool_call_id: ToolCallId,
        /// Tool kind that executed.
        tool: ToolKind,
        /// Concise summary label for display.
        summary: String,
        /// Whether the tool succeeded.
        ok: bool,
        /// Bounded textual output or error summary.
        output: String,
    },
    /// Prior context compaction divider preserved in the visual transcript.
    Compacted {
        /// Structured summary produced by the compaction step.
        summary: String,
    },
}

/// Structured notifications emitted from `oops-agent` to a frontend surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    /// Emitted once a session actor is ready to accept commands.
    SessionStarted {
        /// Identifier of the active session.
        session_id: SessionId,
    },
    /// Emitted right after `SessionStarted` when resuming a session with completed turns.
    SessionHistory {
        /// Ordered transcript entries reconstructed from completed turns in the journal.
        items: Vec<HistoryItem>,
    },
    /// Emitted when a new user turn begins.
    TurnStarted {
        /// Identifier of the started turn.
        turn_id: TurnId,
    },
    /// Incremental assistant text output for the active turn.
    TextDelta {
        /// Identifier of the active turn.
        turn_id: TurnId,
        /// Incremental UTF-8 text fragment.
        delta: String,
    },
    /// Incremental assistant reasoning/thinking output for the active turn.
    ThinkingDelta {
        /// Identifier of the active turn.
        turn_id: TurnId,
        /// Incremental UTF-8 reasoning text fragment.
        delta: String,
    },
    /// Ephemeral notice emitted before sleeping for a pre-stream HTTP/network retry.
    RetryScheduled {
        /// Identifier of the active turn.
        turn_id: TurnId,
        /// 1-based retry attempt number being scheduled.
        attempt: u32,
        /// Configured maximum retry attempts.
        max_attempts: u32,
        /// Backoff wait duration in milliseconds.
        delay_ms: u64,
        /// Sanitized transient failure reason (never containing secret material).
        reason: String,
    },
    /// Emitted when a tool invocation begins executing.
    ToolCallStarted {
        /// Identifier of the active turn.
        turn_id: TurnId,
        /// Identifier of the tool invocation.
        tool_call_id: ToolCallId,
        /// Tool being invoked.
        tool: ToolKind,
        /// Concise human-readable action summary.
        summary: String,
    },
    /// Ephemeral live output chunk streamed while a tool (such as `bash`) is executing.
    ToolOutputDelta {
        /// Identifier of the active turn.
        turn_id: TurnId,
        /// Identifier of the running tool invocation.
        tool_call_id: ToolCallId,
        /// Incremental bounded UTF-8 output fragment.
        delta: String,
    },
    /// Emitted when a tool invocation finishes (or is denied/rejected).
    ToolCallCompleted {
        /// Identifier of the active turn.
        turn_id: TurnId,
        /// Identifier of the tool invocation.
        tool_call_id: ToolCallId,
        /// Tool that completed.
        tool: ToolKind,
        /// Whether the tool succeeded.
        ok: bool,
        /// Bounded textual output or error summary.
        output: String,
    },
    /// Emitted when a gated tool requires user approval before executing.
    ApprovalRequested {
        /// Identifier of the active turn.
        turn_id: TurnId,
        /// Details of the pending approval.
        request: ApprovalRequest,
    },
    /// Normalized token and prompt-cache usage reported for a completed model step.
    UsageUpdated {
        /// Identifier of the active turn.
        turn_id: TurnId,
        /// Usage counters for the latest model step (reflecting current context fill).
        step_usage: TokenUsage,
        /// Cumulative token usage across the active session.
        session_usage: TokenUsage,
    },
    /// Emitted when the active turn finishes cleanly.
    TurnCompleted {
        /// Identifier of the completed turn.
        turn_id: TurnId,
    },
    /// Emitted when the active turn fails or is cancelled before completion.
    TurnFailed {
        /// Identifier of the failed turn.
        turn_id: TurnId,
        /// Human-readable failure reason (never containing secret material).
        reason: String,
    },
    /// Emitted when an incoming command is rejected without affecting any active turn.
    CommandRejected {
        /// Human-readable rejection reason (never containing secret material).
        reason: String,
    },
    /// Emitted after the active session's provider or model configuration changes durably.
    ConfigUpdated {
        /// Active provider protocol after the update.
        provider: ProviderKind,
        /// Active model identifier after the update.
        model: String,
    },
    /// Emitted after older conversation turns are durably compacted into a summary.
    ContextCompacted {
        /// Structured summary now anchoring outbound model context.
        summary: String,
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
            },
        };

        let json = serde_json::to_string(&event).expect("serialize event");
        assert!(json.contains("\"type\":\"approval_requested\""));
        assert!(json.contains("\"tool\":\"edit\""));
        assert!(json.contains("\"diff_preview\""));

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
    fn event_deserialization_rejects_unknown_fields() {
        let raw = r#"{"type":"turn_started","turn_id":"t1","unexpected":true}"#;
        assert!(serde_json::from_str::<Event>(raw).is_err());
    }
}
