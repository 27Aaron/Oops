use std::collections::HashSet;

use oops_proto::{ApprovalDecision, ToolKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermissionCheck {
    Allowed,
    NeedsApproval,
}

#[derive(Debug, Default)]
pub(crate) struct PermissionGate {
    yolo: bool,
    session_allowed: HashSet<ToolKind>,
}

impl PermissionGate {
    #[must_use]
    pub(crate) fn new(yolo: bool) -> Self {
        Self {
            yolo,
            session_allowed: HashSet::new(),
        }
    }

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
