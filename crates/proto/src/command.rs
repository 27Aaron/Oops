use serde::{Deserialize, Serialize};

use crate::{ProviderKind, ToolCallId};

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
        /// Optional corrective guidance attached when denying a tool call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
    },
    /// Request cancellation of the currently running turn, if any.
    CancelTurn,
    /// Hot-switch the active model identifier in place while the session is idle.
    SwitchModel {
        /// New model identifier.
        model: String,
    },
    /// Hot-switch the active provider protocol (and optional model) in place while idle.
    SwitchProvider {
        /// Target provider wire protocol.
        provider: ProviderKind,
        /// Optional explicit model override instead of the target profile's default model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// Compact prior conversation turns into a structured summary while preserving recent turns.
    Compact {
        /// Optional focus instructions guiding what details to preserve in the summary.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_round_trips_with_explicit_type_tag() {
        let cmd = Command::ResolveApproval {
            tool_call_id: ToolCallId::parse("call-9").expect("valid id"),
            decision: ApprovalDecision::AllowSession,
            feedback: None,
        };

        let json = serde_json::to_string(&cmd).expect("serialize command");
        assert!(json.contains("\"type\":\"resolve_approval\""));
        assert!(json.contains("\"decision\":\"allow_session\""));
        assert!(!json.contains("feedback"));

        let decoded: Command = serde_json::from_str(&json).expect("deserialize command");
        assert_eq!(decoded, cmd);

        // Legacy payload omitting `feedback` deserializes cleanly, and explicit feedback round-trips.
        let legacy = r#"{"type":"resolve_approval","tool_call_id":"call-9","decision":"deny"}"#;
        let decoded_legacy: Command = serde_json::from_str(legacy).expect("deserialize legacy");
        assert_eq!(
            decoded_legacy,
            Command::ResolveApproval {
                tool_call_id: ToolCallId::parse("call-9").expect("valid id"),
                decision: ApprovalDecision::Deny,
                feedback: None,
            }
        );

        let with_feedback = Command::ResolveApproval {
            tool_call_id: ToolCallId::parse("call-10").expect("valid id"),
            decision: ApprovalDecision::Deny,
            feedback: Some("use cargo test --locked instead".to_string()),
        };
        let fb_json = serde_json::to_string(&with_feedback).expect("serialize feedback");
        assert!(fb_json.contains("\"feedback\":\"use cargo test --locked instead\""));
        let decoded_fb: Command = serde_json::from_str(&fb_json).expect("deserialize feedback");
        assert_eq!(decoded_fb, with_feedback);
    }
}
