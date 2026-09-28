use serde::{Deserialize, Serialize};

use crate::{
    PermissionMode, PermissionRuleBucket, ProviderKind, ReasoningEffort, ToolCallId, TurnId,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BackgroundTaskAction {
    List,
    Status { task_id: String },
    Output { task_id: String },
    Kill { task_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpAction {
    Status,
    Reload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RewindScope {
    /// Rewinds conversation history only, leaving workspace files untouched.
    ConversationOnly,
    /// Restores workspace files from local checkpoints only, leaving conversation intact.
    FilesOnly,
    /// Rewinds both conversation history and workspace files back to the target checkpoint.
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    /// Permits this tool kind for the remainder of the session.
    AllowSession,
    /// Persists an allow rule into `<workspace>/.oops/config.toml` and permits the action.
    AllowProject,
    Deny,
}

/// Commands sent from a frontend surface to `oops-agent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    SubmitPrompt {
        prompt: String,
    },
    ResolveApproval {
        tool_call_id: ToolCallId,
        decision: ApprovalDecision,
        /// Optional guidance returned to the model on denial.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
    },
    CancelTurn,
    /// Switches the active model in place while idle.
    SwitchModel {
        model: String,
    },
    /// Switches the active provider in place while idle.
    SwitchProvider {
        provider: ProviderKind,
        /// Overrides the target profile's default model when set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// Switches the active reasoning effort tier in place while idle (`None` disables explicit effort).
    SwitchReasoningEffort {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<ReasoningEffort>,
    },
    /// Switches the active runtime permission admission mode while idle.
    SwitchPermissionMode {
        mode: PermissionMode,
    },
    /// Validates, persists to `.oops/config.toml`, and activates a permission rule immediately while idle.
    AddPermissionRule {
        bucket: PermissionRuleBucket,
        rule: String,
    },
    /// Compacts earlier turns into a summary while preserving recent turns.
    Compact {
        /// Optional instructions for what the summary should preserve.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
    },
    /// Executes a user-authored local shell command inside the workspace root while idle.
    RunLocalShell {
        command: String,
    },
    /// Rewinds conversation history and/or workspace files back to a prior turn checkpoint while idle.
    Rewind {
        target_turn_id: TurnId,
        scope: RewindScope,
    },
    /// Inspects or terminates session-owned background bash tasks.
    BackgroundTaskAction {
        action: BackgroundTaskAction,
    },
    /// Inspects connected MCP servers/tools or reconnects/reloads them.
    McpAction {
        action: McpAction,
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

        let local_shell = Command::RunLocalShell {
            command: "git status --short".to_string(),
        };
        let shell_json = serde_json::to_string(&local_shell).expect("serialize local shell");
        assert!(shell_json.contains("\"type\":\"run_local_shell\""));
        let decoded_shell: Command =
            serde_json::from_str(&shell_json).expect("deserialize local shell");
        assert_eq!(decoded_shell, local_shell);

        let bg_kill = Command::BackgroundTaskAction {
            action: BackgroundTaskAction::Kill {
                task_id: "bg-1".to_string(),
            },
        };
        let bg_json = serde_json::to_string(&bg_kill).expect("serialize bg action");
        assert_eq!(
            serde_json::from_str::<Command>(&bg_json).expect("deserialize bg action"),
            bg_kill
        );
        assert!(
            serde_json::from_str::<Command>(
                r#"{"type":"background_task_action","action":{"kind":"kill"}}"#
            )
            .is_err()
        );

        let mcp_reload = Command::McpAction {
            action: McpAction::Reload,
        };
        let mcp_json = serde_json::to_string(&mcp_reload).expect("serialize mcp action");
        assert_eq!(
            serde_json::from_str::<Command>(&mcp_json).expect("deserialize mcp action"),
            mcp_reload
        );
    }
}
