use std::collections::HashSet;

use oops_proto::{ApprovalDecision, ToolKind};

/// Outcome of evaluating whether a tool invocation may proceed automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermissionCheck {
    /// Tool call may execute immediately.
    Allowed,
    /// Tool call must pause for an explicit [`ApprovalDecision`].
    NeedsApproval,
}

/// Actor-owned tiered permission gate for a single session.
#[derive(Debug, Default)]
pub(crate) struct PermissionGate {
    yolo: bool,
    session_allowed: HashSet<ToolKind>,
}

impl PermissionGate {
    /// Creates a permission gate configured with `--yolo` mode.
    #[must_use]
    pub(crate) fn new(yolo: bool) -> Self {
        Self {
            yolo,
            session_allowed: HashSet::new(),
        }
    }

    /// Checks whether `tool` is pre-authorized or requires interactive approval.
    #[must_use]
    pub(crate) fn check(&self, tool: ToolKind) -> PermissionCheck {
        if matches!(
            tool,
            ToolKind::Read | ToolKind::Ls | ToolKind::Glob | ToolKind::Grep
        ) || self.yolo
            || self.session_allowed.contains(&tool)
        {
            PermissionCheck::Allowed
        } else {
            PermissionCheck::NeedsApproval
        }
    }

    /// Applies a user's [`ApprovalDecision`] and returns `true` if execution is permitted.
    pub(crate) fn apply_decision(&mut self, tool: ToolKind, decision: ApprovalDecision) -> bool {
        match decision {
            ApprovalDecision::AllowOnce => true,
            ApprovalDecision::AllowSession => {
                self.session_allowed.insert(tool);
                true
            }
            ApprovalDecision::Deny => false,
        }
    }
}
