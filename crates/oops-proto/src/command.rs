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
    Shutdown,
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
            Command::Shutdown,
        ];

        for cmd in commands {
            let json = serde_json::to_string(&cmd).unwrap();
            assert!(json.contains("\"type\":"));
            assert_eq!(serde_json::from_str::<Command>(&json).unwrap(), cmd);
        }

        assert!(serde_json::from_str::<Command>(r#"{"type":"fork","entry_id":""}"#).is_err());
        assert!(
            serde_json::from_str::<Command>(
                r#"{"type":"approve_tool","tool_use_id":"  ","decision":{"type":"allow_once"}}"#
            )
            .is_err()
        );
    }
}
