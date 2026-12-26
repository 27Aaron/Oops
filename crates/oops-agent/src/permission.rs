use std::collections::HashSet;

use oops_proto::{ApprovalPreview, PermissionMode, ToolCallId};

use crate::tools::{ToolCapability, ToolInspection, ToolRegistry, truncate_generic};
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
    tools: ToolRegistry,
    session_allowed: HashSet<String>,
}

impl PermissionPolicy {
    pub fn new(mode: PermissionMode, workspace: WorkspaceRoot, tools: ToolRegistry) -> Self {
        Self {
            mode,
            workspace,
            tools,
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

    /// 记录当前会话内放行的工具；仅允许对非 `Restricted`（如 `FileEdit`）工具授予会话级放行。
    pub fn allow_for_session(&mut self, tool_name: &str) {
        if self.tools.capability(tool_name) != ToolCapability::FileEdit {
            return;
        }
        self.session_allowed.insert(tool_name.to_owned());
    }

    pub fn evaluate(&self, request: &PermissionRequest) -> PermissionOutcome {
        let tool = self.tools.get(&request.tool_name);
        let capability = tool.map_or(ToolCapability::Restricted, |t| t.capability());
        if capability == ToolCapability::ReadOnly {
            return PermissionOutcome::Allow;
        }

        let auto_allowed = self.mode == PermissionMode::Yolo
            || (capability == ToolCapability::FileEdit
                && (self.mode == PermissionMode::AutoEdit
                    || self.session_allowed.contains(&request.tool_name)));

        let Some(tool) = tool else {
            return if auto_allowed {
                PermissionOutcome::Allow
            } else {
                PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!(
                        "{} {}",
                        request.tool_name, request.input_json
                    )),
                })
            };
        };

        // 无论是否自动放行，都必须先由工具执行工作区越界预检；仅需审批时才生成预览。
        match tool.inspect(&request.input_json, &self.workspace, !auto_allowed) {
            ToolInspection::WorkspaceEscape(reason) => PermissionOutcome::Deny(reason),
            ToolInspection::Safe => {
                if auto_allowed {
                    PermissionOutcome::Allow
                } else {
                    PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
                        summary: truncate_generic(&format!(
                            "{} {}",
                            request.tool_name, request.input_json
                        )),
                    })
                }
            }
            ToolInspection::Preview(preview) => {
                if auto_allowed {
                    PermissionOutcome::Allow
                } else {
                    PermissionOutcome::NeedApproval(preview)
                }
            }
        }
    }

    /// 异步评估权限，将阻塞文件读取与 diff 计算放到 blocking 线程池执行。
    pub async fn evaluate_async(&self, request: &PermissionRequest) -> PermissionOutcome {
        if self.tools.is_read_only(&request.tool_name) {
            return PermissionOutcome::Allow;
        }
        let policy = self.clone();
        let req = request.clone();
        tokio::task::spawn_blocking(move || policy.evaluate(&req))
            .await
            .unwrap_or_else(|_| self.evaluate(request))
    }
}

fn mode_rank(mode: PermissionMode) -> u8 {
    match mode {
        PermissionMode::Default => 0,
        PermissionMode::AutoEdit => 1,
        PermissionMode::Yolo => 2,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use oops_proto::{OopsError, ToolSpec};

    use crate::llm::BoxFuture;
    use crate::tools::{
        MAX_GENERIC_PREVIEW_BYTES, MAX_PREVIEW_DIFF_BYTES, Tool, ToolContext, ToolOutput,
        default_tools,
    };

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
            tool_use_id: ToolCallId::parse("c1").unwrap(),
            tool_name: tool.into(),
            input_json: input.into(),
        }
    }

    struct CustomTool {
        name: &'static str,
        capability: ToolCapability,
    }

    impl Tool for CustomTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "custom test tool".into(),
                input_schema_json: r#"{"type":"object"}"#.into(),
            }
        }

        fn capability(&self) -> ToolCapability {
            self.capability
        }

        fn execute<'a>(
            &'a self,
            _input_json: &'a str,
            _ctx: &'a ToolContext,
        ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
            Box::pin(async { Ok(ToolOutput::ok("ok")) })
        }
    }

    #[test]
    fn enforces_mode_matrix_and_session_allowlist() {
        let (dir, ws) = temp_ws("matrix");
        fs::write(dir.join("a.rs"), "let x = 1;\n").unwrap();
        let mut policy = PermissionPolicy::new(PermissionMode::Default, ws, default_tools());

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
    fn honors_custom_tool_capabilities_without_hardcoded_names() {
        let (dir, ws) = temp_ws("custom_caps");
        let tools = ToolRegistry::new(vec![
            Arc::new(CustomTool {
                name: "inspect_ast",
                capability: ToolCapability::ReadOnly,
            }),
            Arc::new(CustomTool {
                name: "format_file",
                capability: ToolCapability::FileEdit,
            }),
            Arc::new(CustomTool {
                name: "deploy_script",
                capability: ToolCapability::Restricted,
            }),
        ]);
        let mut policy = PermissionPolicy::new(PermissionMode::Default, ws, tools);

        assert_eq!(
            policy.evaluate(&req("inspect_ast", "{}")),
            PermissionOutcome::Allow
        );
        assert!(matches!(
            policy.evaluate(&req("format_file", "{}")),
            PermissionOutcome::NeedApproval(_)
        ));
        assert!(matches!(
            policy.evaluate(&req("deploy_script", "{}")),
            PermissionOutcome::NeedApproval(_)
        ));

        // Restricted 自定义工具同样禁止会话级免批。
        policy.allow_for_session("deploy_script");
        assert!(matches!(
            policy.evaluate(&req("deploy_script", "{}")),
            PermissionOutcome::NeedApproval(_)
        ));

        // FileEdit 自定义工具支持会话级免批与 AutoEdit。
        policy.allow_for_session("format_file");
        assert_eq!(
            policy.evaluate(&req("format_file", "{}")),
            PermissionOutcome::Allow
        );
        policy.set_mode(PermissionMode::Default);
        assert!(matches!(
            policy.evaluate(&req("format_file", "{}")),
            PermissionOutcome::NeedApproval(_)
        ));
        policy.set_mode(PermissionMode::AutoEdit);
        assert_eq!(
            policy.evaluate(&req("format_file", "{}")),
            PermissionOutcome::Allow
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_to_stricter_mode_clears_session_allowlist() {
        let (dir, ws) = temp_ws("stricter_clears");
        let mut policy = PermissionPolicy::new(PermissionMode::Default, ws, default_tools());

        policy.allow_for_session("write");
        assert_eq!(
            policy.evaluate(&req("write", r#"{"path":"a.txt","content":"1"}"#)),
            PermissionOutcome::Allow
        );

        // 放宽至 AutoEdit 时保留既有会话放行。
        policy.set_mode(PermissionMode::AutoEdit);
        assert!(policy.session_allowed.contains("write"));

        // 降回更严格的 Default 模式时清空 session_allowed。
        policy.set_mode(PermissionMode::Default);
        assert!(policy.session_allowed.is_empty());
        assert!(matches!(
            policy.evaluate(&req("write", r#"{"path":"a.txt","content":"1"}"#)),
            PermissionOutcome::NeedApproval(_)
        ));

        // 从 Yolo 切回 AutoEdit（更严格）同样清空 session_allowed。
        policy.allow_for_session("write");
        policy.set_mode(PermissionMode::Yolo);
        policy.set_mode(PermissionMode::AutoEdit);
        assert!(policy.session_allowed.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn denies_workspace_escape_directly_across_modes() {
        let (dir, ws) = temp_ws("escape_deny");
        let mut policy = PermissionPolicy::new(PermissionMode::Default, ws, default_tools());

        for mode in [
            PermissionMode::Default,
            PermissionMode::AutoEdit,
            PermissionMode::Yolo,
        ] {
            policy.set_mode(mode);
            assert!(matches!(
                policy.evaluate(&req(
                    "write",
                    r#"{"path":"../outside.txt","content":"pwn"}"#
                )),
                PermissionOutcome::Deny(_)
            ));
            assert!(matches!(
                policy.evaluate(&req(
                    "edit",
                    r#"{"path":"../outside.txt","old_string":"a","new_string":"b"}"#
                )),
                PermissionOutcome::Deny(_)
            ));
            assert!(matches!(
                policy.evaluate(&req("bash", r#"{"command":"ls","workdir":".."}"#)),
                PermissionOutcome::Deny(_)
            ));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_preview_distinguishes_binary_overwrite_and_new_file() {
        let (dir, ws) = temp_ws("binary_write");
        fs::write(dir.join("bin.dat"), [0xffu8, 0x00, 0xfe, 0x80]).unwrap();
        let policy = PermissionPolicy::new(PermissionMode::Default, ws, default_tools());

        let bin_outcome = policy.evaluate(&req(
            "write",
            r#"{"path":"bin.dat","content":"plain text"}"#,
        ));
        assert!(matches!(
            bin_outcome,
            PermissionOutcome::NeedApproval(ApprovalPreview::Generic { ref summary })
                if summary.contains("overwrite") && summary.contains("binary")
        ));

        let new_outcome =
            policy.evaluate(&req("write", r#"{"path":"fresh.txt","content":"hello\n"}"#));
        assert!(matches!(
            new_outcome,
            PermissionOutcome::NeedApproval(ApprovalPreview::Diff { ref unified_diff, .. })
                if unified_diff.contains("+hello")
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_preview_matches_execution_validation_and_caps_diff_and_generic() {
        let (dir, ws) = temp_ws("edit_conflict");
        fs::write(dir.join("dup.txt"), "foo\nbar\nfoo\n").unwrap();
        let big_lines: String = (0..1200).map(|i| format!("line-{i}-你好世界\n")).collect();
        fs::write(dir.join("big.txt"), &big_lines).unwrap();
        let policy = PermissionPolicy::new(PermissionMode::Default, ws, default_tools());

        let same_str = policy.evaluate(&req(
            "edit",
            r#"{"path":"dup.txt","old_string":"bar","new_string":"bar"}"#,
        ));
        assert!(matches!(
            same_str,
            PermissionOutcome::NeedApproval(ApprovalPreview::Generic { ref summary })
                if summary.contains("new_string equals old_string")
        ));

        // 未知字段与 execute 一致被 deny_unknown_fields 拒绝，降级为 Generic 预览而非假 diff。
        let unknown_field = policy.evaluate(&req(
            "edit",
            r#"{"path":"dup.txt","old_string":"bar","new_string":"qux","unexpected":true}"#,
        ));
        assert!(matches!(
            unknown_field,
            PermissionOutcome::NeedApproval(ApprovalPreview::Generic { .. })
        ));

        let conflict = policy.evaluate(&req(
            "edit",
            r#"{"path":"dup.txt","old_string":"foo","new_string":"baz"}"#,
        ));
        assert!(matches!(
            conflict,
            PermissionOutcome::NeedApproval(ApprovalPreview::Generic { ref summary })
                if summary.contains("conflict") && summary.contains("2 times")
        ));

        let replace_all = policy.evaluate(&req(
            "edit",
            r#"{"path":"dup.txt","old_string":"foo","new_string":"baz","replace_all":true}"#,
        ));
        assert!(matches!(
            replace_all,
            PermissionOutcome::NeedApproval(ApprovalPreview::Diff { ref unified_diff, .. })
                if unified_diff.contains("-foo") && unified_diff.contains("+baz")
        ));

        let big_diff = policy.evaluate(&req(
            "write",
            &serde_json::json!({
                "path": "big.txt",
                "content": "replaced\n"
            })
            .to_string(),
        ));
        assert!(matches!(
            big_diff,
            PermissionOutcome::NeedApproval(ApprovalPreview::Diff { ref unified_diff, .. })
                if unified_diff.contains("[truncated:") && unified_diff.len() <= MAX_PREVIEW_DIFF_BYTES + 128
        ));

        let huge_generic = policy.evaluate(&req("custom_tool", &"中".repeat(2000)));
        assert!(matches!(
            huge_generic,
            PermissionOutcome::NeedApproval(ApprovalPreview::Generic { ref summary })
                if summary.ends_with("...[truncated]") && summary.len() <= MAX_GENERIC_PREVIEW_BYTES + 32
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preview_rejects_fifo_without_blocking_and_supports_async_eval() {
        let (dir, ws) = temp_ws("fifo_preview");
        let fifo = dir.join("pipe.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());

        let policy = PermissionPolicy::new(PermissionMode::Default, ws, default_tools());

        let edit_fifo = policy
            .evaluate_async(&req(
                "edit",
                r#"{"path":"pipe.fifo","old_string":"a","new_string":"b"}"#,
            ))
            .await;
        assert!(matches!(
            edit_fifo,
            PermissionOutcome::NeedApproval(ApprovalPreview::Generic { ref summary })
                if summary.contains("not a regular file")
        ));

        let write_fifo = policy
            .evaluate_async(&req("write", r#"{"path":"pipe.fifo","content":"hello"}"#))
            .await;
        assert!(matches!(
            write_fifo,
            PermissionOutcome::NeedApproval(ApprovalPreview::Generic { ref summary })
                if summary.contains("not a regular file")
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
