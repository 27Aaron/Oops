use oops_proto::ToolCallId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRequest {
    pub tool_use_id: ToolCallId,
    pub tool_name: String,
    pub input_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionOutcome {
    Allow,
    Deny(String),
}

pub trait PermissionGate: Send + Sync {
    fn check(&self, request: &PermissionRequest) -> PermissionOutcome;
}

/// M2 默认放行门禁，M3 将在此接点启用交互式审批策略。
#[derive(Debug, Default, Clone, Copy)]
pub struct AutoAllowGate;

impl PermissionGate for AutoAllowGate {
    fn check(&self, _request: &PermissionRequest) -> PermissionOutcome {
        PermissionOutcome::Allow
    }
}
