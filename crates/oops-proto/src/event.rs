use serde::{Deserialize, Serialize};

use crate::error::ErrorCode;
use crate::id::{EntryId, SessionId, ToolCallId, TurnId};
use crate::message::{StopReason, TokenUsage};
use crate::permission::ApprovalPreview;
use crate::session::BranchNode;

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
}
