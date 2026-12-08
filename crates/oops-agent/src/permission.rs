use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::Path;

use oops_proto::{ApprovalPreview, OopsError, PermissionMode, ToolCallId};
use serde::Deserialize;
use similar::TextDiff;

use crate::tools::is_read_only_tool;
use crate::workspace::WorkspaceRoot;

const MAX_PREVIEW_FILE_BYTES: u64 = 256 * 1024;
const MAX_PREVIEW_DIFF_BYTES: usize = 16 * 1024;
const MAX_GENERIC_PREVIEW_BYTES: usize = 1024;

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
        if is_read_only_tool(&request.tool_name) {
            return PermissionOutcome::Allow;
        }
        if let Some(reason) =
            check_workspace_escape(&self.workspace, &request.tool_name, &request.input_json)
        {
            return PermissionOutcome::Deny(reason);
        }
        if self.mode == PermissionMode::Yolo {
            return PermissionOutcome::Allow;
        }
        if request.tool_name != "bash" && self.session_allowed.contains(&request.tool_name) {
            return PermissionOutcome::Allow;
        }
        if self.mode == PermissionMode::AutoEdit && is_file_edit_tool(&request.tool_name) {
            return PermissionOutcome::Allow;
        }
        build_preview_outcome(&self.workspace, &request.tool_name, &request.input_json)
    }

    /// 异步评估权限，将阻塞文件读取与 diff 计算放到 blocking 线程池执行。
    pub async fn evaluate_async(&self, request: &PermissionRequest) -> PermissionOutcome {
        if is_read_only_tool(&request.tool_name) {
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

enum ReadPreviewOutcome {
    NotFound,
    NotRegularFile,
    TooLarge(u64),
    Binary(usize),
    IoError(String),
    Text(String),
}

fn check_workspace_escape(
    workspace: &WorkspaceRoot,
    tool_name: &str,
    input_json: &str,
) -> Option<String> {
    match tool_name {
        "edit" => {
            let args = serde_json::from_str::<EditPreviewArgs>(input_json).ok()?;
            match workspace.resolve_existing(&args.path) {
                Err(OopsError::PermissionDenied(reason)) => Some(reason),
                _ => None,
            }
        }
        "write" => {
            let args = serde_json::from_str::<WritePreviewArgs>(input_json).ok()?;
            match workspace.resolve_for_write(&args.path) {
                Err(OopsError::PermissionDenied(reason)) => Some(reason),
                _ => None,
            }
        }
        "bash" => {
            let args = serde_json::from_str::<BashPreviewArgs>(input_json).ok()?;
            let workdir = args.workdir.as_deref()?;
            match workspace.resolve_existing(workdir) {
                Err(OopsError::PermissionDenied(reason)) => Some(reason),
                _ => None,
            }
        }
        _ => None,
    }
}

fn build_preview_outcome(
    workspace: &WorkspaceRoot,
    tool_name: &str,
    input_json: &str,
) -> PermissionOutcome {
    match tool_name {
        "edit" => build_edit_preview(workspace, input_json),
        "write" => build_write_preview(workspace, input_json),
        "bash" => build_bash_preview(workspace, input_json),
        _ => PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
            summary: truncate_generic(&format!("{tool_name} {input_json}")),
        }),
    }
}

fn read_regular_file_bounded(path: &Path) -> ReadPreviewOutcome {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return ReadPreviewOutcome::NotFound,
        Err(err) => return ReadPreviewOutcome::IoError(err.to_string()),
    };
    if !meta.file_type().is_file() {
        return ReadPreviewOutcome::NotRegularFile;
    }
    if meta.len() > MAX_PREVIEW_FILE_BYTES {
        return ReadPreviewOutcome::TooLarge(meta.len());
    }
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return ReadPreviewOutcome::NotFound,
        Err(err) => return ReadPreviewOutcome::IoError(err.to_string()),
    };
    let mut raw = Vec::new();
    if let Err(err) = file
        .take(MAX_PREVIEW_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
    {
        return ReadPreviewOutcome::IoError(err.to_string());
    }
    if raw.len() as u64 > MAX_PREVIEW_FILE_BYTES {
        return ReadPreviewOutcome::TooLarge(raw.len() as u64);
    }
    match String::from_utf8(raw) {
        Ok(text) => ReadPreviewOutcome::Text(text),
        Err(err) => ReadPreviewOutcome::Binary(err.into_bytes().len()),
    }
}

fn build_edit_preview(workspace: &WorkspaceRoot, input_json: &str) -> PermissionOutcome {
    let Ok(args) = serde_json::from_str::<EditPreviewArgs>(input_json) else {
        return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
            summary: truncate_generic(input_json),
        });
    };
    let resolved = match workspace.resolve_existing(&args.path) {
        Ok(path) => path,
        Err(OopsError::PermissionDenied(reason)) => return PermissionOutcome::Deny(reason),
        Err(_) => {
            return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
                summary: truncate_generic(&format!("edit {}", args.path)),
            });
        }
    };
    let rel = workspace.display_relative(&resolved);
    let original = match read_regular_file_bounded(&resolved) {
        ReadPreviewOutcome::Text(text) => text,
        ReadPreviewOutcome::NotRegularFile => {
            return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
                summary: truncate_generic(&format!("edit {rel}: target is not a regular file")),
            });
        }
        ReadPreviewOutcome::TooLarge(len) => {
            return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: file exceeds preview limit ({len} bytes)"
                )),
            });
        }
        ReadPreviewOutcome::Binary(len) => {
            return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: target is binary/non-UTF-8 ({len} bytes)"
                )),
            });
        }
        ReadPreviewOutcome::NotFound | ReadPreviewOutcome::IoError(_) => {
            return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
                summary: truncate_generic(&format!("edit {rel}")),
            });
        }
    };

    if args.old_string.is_empty() {
        return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
            summary: truncate_generic(&format!("edit {rel}: old_string is empty (edit will fail)")),
        });
    }
    let match_count = original.matches(&args.old_string).count();
    if match_count == 0 {
        return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
            summary: truncate_generic(&format!(
                "edit {rel}: old_string not found (edit will fail)"
            )),
        });
    }
    if !args.replace_all && match_count > 1 {
        return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
            summary: truncate_generic(&format!(
                "edit {rel}: conflict - old_string matched {match_count} times with replace_all=false (edit will fail)"
            )),
        });
    }
    if args.new_string.len() as u64 > MAX_PREVIEW_FILE_BYTES {
        return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
            summary: truncate_generic(&format!(
                "edit {rel}: replacement exceeds preview limit ({} bytes)",
                args.new_string.len()
            )),
        });
    }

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
    PermissionOutcome::NeedApproval(ApprovalPreview::Diff {
        path: rel,
        unified_diff: truncate_diff(diff, MAX_PREVIEW_DIFF_BYTES),
    })
}

fn build_write_preview(workspace: &WorkspaceRoot, input_json: &str) -> PermissionOutcome {
    let Ok(args) = serde_json::from_str::<WritePreviewArgs>(input_json) else {
        return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
            summary: truncate_generic(input_json),
        });
    };
    let target = match workspace.resolve_for_write(&args.path) {
        Ok(path) => path,
        Err(OopsError::PermissionDenied(reason)) => return PermissionOutcome::Deny(reason),
        Err(_) => {
            return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
                summary: truncate_generic(&format!("write {}", args.path)),
            });
        }
    };
    let rel = workspace.display_relative(&target);
    let original = match read_regular_file_bounded(&target) {
        ReadPreviewOutcome::NotFound => String::new(),
        ReadPreviewOutcome::Text(text) => text,
        ReadPreviewOutcome::NotRegularFile => {
            return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "write {rel}: existing target is not a regular file"
                )),
            });
        }
        ReadPreviewOutcome::TooLarge(len) => {
            return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "overwrite existing file {rel} ({len} bytes) with {} bytes (diff omitted)",
                    args.content.len()
                )),
            });
        }
        ReadPreviewOutcome::Binary(len) => {
            return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "overwrite existing binary/non-UTF-8 file {rel} ({len} bytes) with {} bytes",
                    args.content.len()
                )),
            });
        }
        ReadPreviewOutcome::IoError(msg) => {
            return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "overwrite existing file {rel} (unreadable: {msg}) with {} bytes",
                    args.content.len()
                )),
            });
        }
    };

    if args.content.len() as u64 > MAX_PREVIEW_FILE_BYTES {
        let action = if original.is_empty() {
            "write"
        } else {
            "overwrite"
        };
        return PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
            summary: truncate_generic(&format!(
                "{action} {rel} ({} bytes; diff omitted)",
                args.content.len()
            )),
        });
    }

    let diff = TextDiff::from_lines(&original, &args.content)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{rel}"), &format!("b/{rel}"))
        .to_string();
    PermissionOutcome::NeedApproval(ApprovalPreview::Diff {
        path: rel,
        unified_diff: truncate_diff(diff, MAX_PREVIEW_DIFF_BYTES),
    })
}

fn build_bash_preview(workspace: &WorkspaceRoot, input_json: &str) -> PermissionOutcome {
    match serde_json::from_str::<BashPreviewArgs>(input_json) {
        Ok(args) => {
            if let Some(ref workdir) = args.workdir
                && let Err(OopsError::PermissionDenied(reason)) =
                    workspace.resolve_existing(workdir)
            {
                return PermissionOutcome::Deny(reason);
            }
            PermissionOutcome::NeedApproval(ApprovalPreview::Command {
                command: args.command,
                workdir: args.workdir,
            })
        }
        Err(_) => PermissionOutcome::NeedApproval(ApprovalPreview::Generic {
            summary: truncate_generic(input_json),
        }),
    }
}

fn truncate_diff(diff: String, max_bytes: usize) -> String {
    if diff.len() <= max_bytes {
        return diff;
    }
    let total = diff.len();
    let cut = diff.floor_char_boundary(max_bytes);
    let mut out = diff[..cut].to_owned();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!(
        "[truncated: diff exceeded {max_bytes} bytes (total {total} bytes)]"
    ));
    out
}

fn truncate_generic(raw: &str) -> String {
    if raw.len() <= MAX_GENERIC_PREVIEW_BYTES {
        return raw.to_owned();
    }
    let cut = raw.floor_char_boundary(MAX_GENERIC_PREVIEW_BYTES);
    format!("{}...[truncated]", &raw[..cut])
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

    #[test]
    fn denies_workspace_escape_directly_across_modes() {
        let (dir, ws) = temp_ws("escape_deny");
        let mut policy = PermissionPolicy::new(PermissionMode::Default, ws);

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
        let policy = PermissionPolicy::new(PermissionMode::Default, ws);

        // 已有非 UTF-8 二进制文件不应被当作空新建文件生成全 '+' diff。
        let bin_outcome = policy.evaluate(&req(
            "write",
            r#"{"path":"bin.dat","content":"plain text"}"#,
        ));
        assert!(matches!(
            bin_outcome,
            PermissionOutcome::NeedApproval(ApprovalPreview::Generic { ref summary })
                if summary.contains("overwrite") && summary.contains("binary")
        ));

        // 不存在的新文件正常生成 diff 预览。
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
    fn edit_preview_reports_multi_match_conflict_and_caps_diff_and_generic() {
        let (dir, ws) = temp_ws("edit_conflict");
        fs::write(dir.join("dup.txt"), "foo\nbar\nfoo\n").unwrap();
        let big_lines: String = (0..1200).map(|i| format!("line-{i}-你好世界\n")).collect();
        fs::write(dir.join("big.txt"), &big_lines).unwrap();
        let policy = PermissionPolicy::new(PermissionMode::Default, ws);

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

        let policy = PermissionPolicy::new(PermissionMode::Default, ws);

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
