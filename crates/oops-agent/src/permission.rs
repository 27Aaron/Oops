use std::collections::HashSet;
use std::fs;

use oops_proto::{ApprovalPreview, PermissionMode, ToolCallId};
use serde::Deserialize;
use similar::TextDiff;

use crate::workspace::WorkspaceRoot;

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
    NeedApproval(ApprovalPreview),
}

#[derive(Debug, Clone)]
pub struct PermissionPolicy {
    mode: PermissionMode,
    workspace: WorkspaceRoot,
    session_allowed: HashSet<String>,
}

impl PermissionPolicy {
    pub fn new(mode: PermissionMode, workspace: WorkspaceRoot) -> Self {
        Self {
            mode,
            workspace,
            session_allowed: HashSet::new(),
        }
    }

    pub fn mode(&self) -> PermissionMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: PermissionMode) {
        if mode_rank(mode) < mode_rank(self.mode) || mode == PermissionMode::Default {
            self.session_allowed.clear();
        }
        self.mode = mode;
    }

    /// 记录当前会话内放行的工具；禁止对 `bash` 授予全会话无差别放行。
    pub fn allow_for_session(&mut self, tool_name: &str) {
        if tool_name == "bash" {
            return;
        }
        self.session_allowed.insert(tool_name.to_owned());
    }

    pub fn evaluate(&self, request: &PermissionRequest) -> PermissionOutcome {
        if self.mode == PermissionMode::Yolo || is_read_only_tool(&request.tool_name) {
            return PermissionOutcome::Allow;
        }
        if request.tool_name != "bash" && self.session_allowed.contains(&request.tool_name) {
            return PermissionOutcome::Allow;
        }
        if self.mode == PermissionMode::AutoEdit && is_file_edit_tool(&request.tool_name) {
            return PermissionOutcome::Allow;
        }
        PermissionOutcome::NeedApproval(build_preview(
            &self.workspace,
            &request.tool_name,
            &request.input_json,
        ))
    }
}

fn mode_rank(mode: PermissionMode) -> u8 {
    match mode {
        PermissionMode::Default => 0,
        PermissionMode::AutoEdit => 1,
        PermissionMode::Yolo => 2,
    }
}

fn is_read_only_tool(name: &str) -> bool {
    matches!(name, "read" | "glob" | "grep")
}

fn is_file_edit_tool(name: &str) -> bool {
    matches!(name, "write" | "edit")
}

#[derive(Deserialize)]
struct EditPreviewArgs {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Deserialize)]
struct WritePreviewArgs {
    path: String,
    content: String,
}

#[derive(Deserialize)]
struct BashPreviewArgs {
    command: String,
    #[serde(default)]
    workdir: Option<String>,
}

fn build_preview(workspace: &WorkspaceRoot, tool_name: &str, input_json: &str) -> ApprovalPreview {
    match tool_name {
        "edit" => build_edit_preview(workspace, input_json),
        "write" => build_write_preview(workspace, input_json),
        "bash" => build_bash_preview(input_json),
        _ => ApprovalPreview::Generic {
            summary: format!("{tool_name} {input_json}"),
        },
    }
}

fn build_edit_preview(workspace: &WorkspaceRoot, input_json: &str) -> ApprovalPreview {
    let Ok(args) = serde_json::from_str::<EditPreviewArgs>(input_json) else {
        return ApprovalPreview::Generic {
            summary: input_json.to_owned(),
        };
    };
    let Ok(resolved) = workspace.resolve_existing(&args.path) else {
        return ApprovalPreview::Generic {
            summary: format!("edit {}", args.path),
        };
    };
    let rel = workspace.display_relative(&resolved);
    let Ok(original) = fs::read_to_string(&resolved) else {
        return ApprovalPreview::Generic {
            summary: format!("edit {rel}"),
        };
    };
    let updated = if args.replace_all {
        original.replace(&args.old_string, &args.new_string)
    } else {
        original.replacen(&args.old_string, &args.new_string, 1)
    };
    let diff = TextDiff::from_lines(&original, &updated)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{rel}"), &format!("b/{rel}"))
        .to_string();
    ApprovalPreview::Diff {
        path: rel,
        unified_diff: diff,
    }
}

fn build_write_preview(workspace: &WorkspaceRoot, input_json: &str) -> ApprovalPreview {
    let Ok(args) = serde_json::from_str::<WritePreviewArgs>(input_json) else {
        return ApprovalPreview::Generic {
            summary: input_json.to_owned(),
        };
    };
    let Ok(target) = workspace.resolve_for_write(&args.path) else {
        return ApprovalPreview::Generic {
            summary: format!("write {}", args.path),
        };
    };
    let rel = workspace.display_relative(&target);
    let original = fs::read_to_string(&target).unwrap_or_default();
    let diff = TextDiff::from_lines(&original, &args.content)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{rel}"), &format!("b/{rel}"))
        .to_string();
    ApprovalPreview::Diff {
        path: rel,
        unified_diff: diff,
    }
}

fn build_bash_preview(input_json: &str) -> ApprovalPreview {
    match serde_json::from_str::<BashPreviewArgs>(input_json) {
        Ok(args) => ApprovalPreview::Command {
            command: args.command,
            workdir: args.workdir,
        },
        Err(_) => ApprovalPreview::Generic {
            summary: input_json.to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_ws(tag: &str) -> (PathBuf, WorkspaceRoot) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("oops-perm-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let ws = WorkspaceRoot::new(&dir).unwrap();
        (dir, ws)
    }

    fn req(tool: &str, input: &str) -> PermissionRequest {
        PermissionRequest {
            tool_use_id: ToolCallId::new("c1"),
            tool_name: tool.into(),
            input_json: input.into(),
        }
    }

    #[test]
    fn enforces_mode_matrix_and_session_allowlist() {
        let (dir, ws) = temp_ws("matrix");
        fs::write(dir.join("a.rs"), "let x = 1;\n").unwrap();
        let mut policy = PermissionPolicy::new(PermissionMode::Default, ws);

        assert_eq!(
            policy.evaluate(&req("read", r#"{"path":"a.rs"}"#)),
            PermissionOutcome::Allow
        );

        let edit_outcome = policy.evaluate(&req(
            "edit",
            r#"{"path":"a.rs","old_string":"1","new_string":"2"}"#,
        ));
        assert!(matches!(
            edit_outcome,
            PermissionOutcome::NeedApproval(ApprovalPreview::Diff { ref unified_diff, .. })
                if unified_diff.contains("-let x = 1;") && unified_diff.contains("+let x = 2;")
        ));

        let bash_outcome = policy.evaluate(&req("bash", r#"{"command":"cargo test"}"#));
        assert_eq!(
            bash_outcome,
            PermissionOutcome::NeedApproval(ApprovalPreview::Command {
                command: "cargo test".into(),
                workdir: None,
            })
        );

        policy.allow_for_session("bash");
        assert_eq!(
            policy.evaluate(&req("bash", r#"{"command":"ls"}"#)),
            PermissionOutcome::NeedApproval(ApprovalPreview::Command {
                command: "ls".into(),
                workdir: None,
            })
        );

        policy.allow_for_session("write");
        assert_eq!(
            policy.evaluate(&req("write", r#"{"path":"b.rs","content":"hi"}"#)),
            PermissionOutcome::Allow
        );

        policy.set_mode(PermissionMode::AutoEdit);
        assert_eq!(
            policy.evaluate(&req("write", r#"{"path":"b.rs","content":"hi"}"#)),
            PermissionOutcome::Allow
        );

        policy.set_mode(PermissionMode::Yolo);
        assert_eq!(
            policy.evaluate(&req("custom_tool", "{}")),
            PermissionOutcome::Allow
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_to_stricter_mode_clears_session_allowlist() {
        let (dir, ws) = temp_ws("stricter_clears");
        let mut policy = PermissionPolicy::new(PermissionMode::Default, ws);

        policy.allow_for_session("write");
        policy.allow_for_session("custom_tool");
        assert_eq!(
            policy.evaluate(&req("write", r#"{"path":"a.txt","content":"1"}"#)),
            PermissionOutcome::Allow
        );
        assert_eq!(
            policy.evaluate(&req("custom_tool", "{}")),
            PermissionOutcome::Allow
        );

        // 放宽至 AutoEdit 时保留既有非 bash 放行。
        policy.set_mode(PermissionMode::AutoEdit);
        assert_eq!(
            policy.evaluate(&req("custom_tool", "{}")),
            PermissionOutcome::Allow
        );

        // 降回更严格的 Default 模式时清空 session_allowed。
        policy.set_mode(PermissionMode::Default);
        assert!(matches!(
            policy.evaluate(&req("write", r#"{"path":"a.txt","content":"1"}"#)),
            PermissionOutcome::NeedApproval(_)
        ));
        assert!(matches!(
            policy.evaluate(&req("custom_tool", "{}")),
            PermissionOutcome::NeedApproval(_)
        ));

        // 从 Yolo 切回 AutoEdit（更严格）同样清空。
        policy.allow_for_session("custom_tool");
        policy.set_mode(PermissionMode::Yolo);
        policy.set_mode(PermissionMode::AutoEdit);
        assert!(matches!(
            policy.evaluate(&req("custom_tool", "{}")),
            PermissionOutcome::NeedApproval(_)
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
