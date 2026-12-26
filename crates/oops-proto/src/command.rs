use serde::{Deserialize, Serialize};

use crate::id::{EntryId, ToolCallId};
use crate::permission::PermissionMode;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AllowSession,
    Deny {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    Prompt {
        text: String,
    },
    Steer {
        text: String,
    },
    FollowUp {
        text: String,
    },
    ApproveTool {
        tool_use_id: ToolCallId,
        decision: ApprovalDecision,
    },
    SetPermissionMode {
        mode: PermissionMode,
    },
    Compact,
    Tree,
    Fork {
        entry_id: EntryId,
    },
    Cancel,
    /// 停止接受后续新回合，待当前活跃任务与已排队跟进回合全部完成后优雅退出。
    Drain,
    Shutdown,
}

impl Command {
    pub fn tag(&self) -> &'static str {
        match self {
            Self::Prompt { .. } => "prompt",
            Self::Steer { .. } => "steer",
            Self::FollowUp { .. } => "follow_up",
            Self::ApproveTool { .. } => "approve_tool",
            Self::SetPermissionMode { .. } => "set_permission_mode",
            Self::Compact => "compact",
            Self::Tree => "tree",
            Self::Fork { .. } => "fork",
            Self::Cancel => "cancel",
            Self::Drain => "drain",
            Self::Shutdown => "shutdown",
        }
    }

    pub fn is_known_tag(tag: &str) -> bool {
        matches!(
            tag,
            "prompt"
                | "steer"
                | "follow_up"
                | "approve_tool"
                | "set_permission_mode"
                | "compact"
                | "tree"
                | "fork"
                | "cancel"
                | "drain"
                | "shutdown"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_decision_roundtrips_json() {
        let cases = [
            (ApprovalDecision::AllowOnce, r#"{"type":"allow_once"}"#),
            (
                ApprovalDecision::AllowSession,
                r#"{"type":"allow_session"}"#,
            ),
            (
                ApprovalDecision::Deny { reason: None },
                r#"{"type":"deny"}"#,
            ),
            (
                ApprovalDecision::Deny {
                    reason: Some("nope".into()),
                },
                r#"{"type":"deny","reason":"nope"}"#,
            ),
        ];

        for (decision, expected) in cases {
            let json = serde_json::to_string(&decision).unwrap();
            assert_eq!(json, expected);
            assert_eq!(
                serde_json::from_str::<ApprovalDecision>(&json).unwrap(),
                decision
            );
        }
    }

    #[test]
    fn command_variants_roundtrip_and_validate_ids() {
        let commands = [
            Command::Prompt { text: "hi".into() },
            Command::Steer {
                text: "focus".into(),
            },
            Command::FollowUp {
                text: "next".into(),
            },
            Command::ApproveTool {
                tool_use_id: ToolCallId::from_index(1),
                decision: ApprovalDecision::AllowOnce,
            },
            Command::SetPermissionMode {
                mode: PermissionMode::AutoEdit,
            },
            Command::Compact,
            Command::Tree,
            Command::Fork {
                entry_id: EntryId::parse("e1").unwrap(),
            },
            Command::Cancel,
            Command::Drain,
            Command::Shutdown,
        ];

        for cmd in commands {
            let tag = cmd.tag();
            assert!(Command::is_known_tag(tag), "missing known tag `{tag}`");
            let json = serde_json::to_string(&cmd).unwrap();
            assert!(
                json.contains(&format!("\"type\":\"{tag}\"")),
                "serialized JSON `{json}` did not match tag `{tag}`"
            );
            assert_eq!(serde_json::from_str::<Command>(&json).unwrap(), cmd);
        }
        assert!(!Command::is_known_tag("unknown"));

        assert!(serde_json::from_str::<Command>(r#"{"type":"fork","entry_id":""}"#).is_err());
        assert!(
            serde_json::from_str::<Command>(
                r#"{"type":"approve_tool","tool_use_id":"  ","decision":{"type":"allow_once"}}"#
            )
            .is_err()
        );
    }
}
