use serde::{Deserialize, Serialize};

use crate::ToolCallId;

/// User decision in response to an [`crate::ApprovalRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// Permit this single tool invocation.
    AllowOnce,
    /// Permit this tool kind for the remainder of the current session.
    AllowSession,
    /// Reject this tool invocation.
    Deny,
}

/// Structured directives sent from a frontend surface to `oops-agent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Submit a user prompt to start a new turn.
    SubmitPrompt {
        /// Prompt text supplied by the user.
        prompt: String,
    },
    /// Respond to a pending tool approval request.
    ResolveApproval {
        /// Identifier of the pending tool call.
        tool_call_id: ToolCallId,
        /// Decision chosen by the user.
        decision: ApprovalDecision,
    },
    /// Request cancellation of the currently running turn, if any.
    CancelTurn,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_round_trips_with_explicit_type_tag() {
        let cmd = Command::ResolveApproval {
            tool_call_id: ToolCallId::parse("call-9").expect("valid id"),
            decision: ApprovalDecision::AllowSession,
        };

        let json = serde_json::to_string(&cmd).expect("serialize command");
        assert!(json.contains("\"type\":\"resolve_approval\""));
        assert!(json.contains("\"decision\":\"allow_session\""));

        let decoded: Command = serde_json::from_str(&json).expect("deserialize command");
        assert_eq!(decoded, cmd);
    }
}
