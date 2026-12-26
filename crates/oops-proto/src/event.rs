use serde::{Deserialize, Serialize};

use crate::error::ErrorCode;
use crate::id::{EntryId, SessionId, ToolCallId, TurnId};
use crate::message::{StopReason, TokenUsage};
use crate::permission::ApprovalPreview;
use crate::session::BranchNode;
use crate::todo::TodoItem;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    SessionOpened {
        session_id: SessionId,
    },
    TurnStarted {
        turn_id: TurnId,
    },
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    ToolCallStarted {
        id: ToolCallId,
        name: String,
    },
    ToolCallDelta {
        id: ToolCallId,
        input_json_delta: String,
    },
    ToolCallCompleted {
        id: ToolCallId,
        name: String,
        input_json: String,
    },
    ApprovalRequired {
        tool_use_id: ToolCallId,
        tool_name: String,
        preview: ApprovalPreview,
    },
    ToolExecutionCompleted {
        id: ToolCallId,
        name: String,
        output: String,
        is_error: bool,
    },
    UsageUpdated {
        usage: TokenUsage,
    },
    TurnCompleted {
        turn_id: TurnId,
        stop_reason: StopReason,
        usage: TokenUsage,
    },
    RetryScheduled {
        attempt: usize,
        max_attempts: usize,
        delay_ms: u64,
        reason: String,
    },
    Compacted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_id: Option<EntryId>,
        summary: String,
        kept_messages: usize,
    },
    SessionTree {
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<EntryId>,
        nodes: Vec<BranchNode>,
    },
    BranchSwitched {
        head: EntryId,
        message_count: usize,
    },
    TodosUpdated {
        items: Vec<TodoItem>,
    },
    Warning {
        message: String,
    },
    Error {
        code: ErrorCode,
        message: String,
        retryable: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_serializes_with_snake_case_tag() {
        let ev = Event::TextDelta {
            text: "hello".into(),
        };
        let json = serde_json::to_string(&ev).unwrap();
        assert_eq!(json, r#"{"type":"text_delta","text":"hello"}"#);
    }

    #[test]
    fn event_wire_contract_remains_compatible() {
        let approval = Event::ApprovalRequired {
            tool_use_id: ToolCallId::from_index(1),
            tool_name: "bash".into(),
            preview: ApprovalPreview::Command {
                command: "ls".into(),
                workdir: Some(".".into()),
            },
        };
        let approval_json = serde_json::to_string(&approval).unwrap();
        assert!(approval_json.contains("\"type\":\"approval_required\""));
        assert!(approval_json.contains("\"tool_use_id\":\"call_1\""));
        assert!(approval_json.contains("\"tool_name\":\"bash\""));
        assert!(approval_json.contains("\"kind\":\"command\""));
        assert_eq!(
            serde_json::from_str::<Event>(&approval_json).unwrap(),
            approval
        );

        let completed = Event::TurnCompleted {
            turn_id: TurnId::from_seq(1),
            stop_reason: StopReason::Unknown("provider_custom".into()),
            usage: TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_input_tokens: 2,
                cache_creation_input_tokens: 1,
            },
        };
        let completed_json = serde_json::to_string(&completed).unwrap();
        assert!(completed_json.contains("\"stop_reason\":\"provider_custom\""));
        assert_eq!(
            serde_json::from_str::<Event>(&completed_json).unwrap(),
            completed
        );

        let compacted = Event::Compacted {
            entry_id: None,
            summary: "ok".into(),
            kept_messages: 3,
        };
        let compacted_json = serde_json::to_string(&compacted).unwrap();
        assert!(!compacted_json.contains("entry_id"));
        assert_eq!(
            serde_json::from_str::<Event>(&compacted_json).unwrap(),
            compacted
        );

        let warning = Event::Warning {
            message: "auto compaction skipped".into(),
        };
        let warning_json = serde_json::to_string(&warning).unwrap();
        assert_eq!(
            warning_json,
            r#"{"type":"warning","message":"auto compaction skipped"}"#
        );
        assert_eq!(
            serde_json::from_str::<Event>(&warning_json).unwrap(),
            warning
        );

        let todos = Event::TodosUpdated {
            items: vec![TodoItem {
                id: "1".into(),
                content: "Verify build".into(),
                status: crate::TodoStatus::Completed,
            }],
        };
        let todos_json = serde_json::to_string(&todos).unwrap();
        assert_eq!(
            todos_json,
            r#"{"type":"todos_updated","items":[{"id":"1","content":"Verify build","status":"completed"}]}"#
        );
        assert_eq!(serde_json::from_str::<Event>(&todos_json).unwrap(), todos);
    }
}
