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
