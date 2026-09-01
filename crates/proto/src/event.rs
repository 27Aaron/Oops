use serde::{Deserialize, Serialize};

use crate::{SessionId, ToolCallId, TurnId};

/// Built-in v0.1 tool kinds exposed by Oops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Read file contents within the workspace boundary.
    Read,
    /// Create or overwrite a file within the workspace boundary.
    Write,
    /// Apply a targeted text edit to a file within the workspace boundary.
    Edit,
    /// Execute a local shell command with timeout and output limits.
    Bash,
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
    /// Emitted when a gated tool requires user approval before executing.
    ApprovalRequested {
        /// Identifier of the active turn.
        turn_id: TurnId,
        /// Details of the pending approval.
        request: ApprovalRequest,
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
            },
        };

        let json = serde_json::to_string(&event).expect("serialize event");
        assert!(json.contains("\"type\":\"approval_requested\""));
        assert!(json.contains("\"tool\":\"edit\""));

        let decoded: Event = serde_json::from_str(&json).expect("deserialize event");
        assert_eq!(decoded, event);
    }

    #[test]
    fn event_deserialization_rejects_unknown_fields() {
        let raw = r#"{"type":"turn_started","turn_id":"t1","unexpected":true}"#;
        assert!(serde_json::from_str::<Event>(raw).is_err());
    }
}
