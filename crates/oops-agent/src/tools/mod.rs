mod background;
mod bash;
mod edit;
mod read;
mod search;
mod spill;
mod todo;
mod write;

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use oops_proto::{ApprovalPreview, Event, OopsError, ToolSpec};
use similar::TextDiff;
use tokio_util::sync::CancellationToken;

use crate::llm::BoxFuture;
use crate::workspace::WorkspaceRoot;

use background::{BackgroundProcessManager, BashKillTool, BashOutputTool};
use bash::BashTool;
use edit::EditTool;
use read::ReadTool;
use search::{GlobTool, GrepTool};
use todo::TodoTool;
use write::WriteTool;

pub(crate) const MAX_PREVIEW_FILE_BYTES: u64 = 256 * 1024;
pub(crate) const MAX_PREVIEW_DIFF_BYTES: usize = 16 * 1024;
pub(crate) const MAX_GENERIC_PREVIEW_BYTES: usize = 1024;
const DIFF_COMPUTE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCapability {
    /// 只读工具：权限策略直接放行（路径边界在 `execute` 内经 `WorkspaceRoot` 校验）；仅当同时满足 `is_concurrent_safe()` 时参与批次并发。
    ReadOnly,
    /// 工作区文件写/改工具：`auto-edit` 模式自动放行，支持 `AllowSession`。
    FileEdit,
    /// 高危或受限工具（含未显式声明能力的自定义工具）：仅 `yolo` 自动放行，禁止 `AllowSession`。
    Restricted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolInspection {
    /// 参数已通过工作区越界检查，当前调用无需生成审批预览。
    Safe,
    /// 参数解析出的路径试图逃出工作区，即便在 `yolo` 模式也必须硬拒绝。
    WorkspaceEscape(String),
    /// 需要用户审批时展示的结构化预览。
    Preview(ApprovalPreview),
}

#[derive(Debug, Clone)]
pub struct ToolContext {
    pub workspace: WorkspaceRoot,
    pub cancel: CancellationToken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    pub(crate) events: Vec<Event>,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            events: Vec::new(),
        }
    }

    pub fn err(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            events: Vec::new(),
        }
    }

    pub(crate) fn with_event(mut self, event: Event) -> Self {
        self.events.push(event);
        self
    }
}

pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    fn capability(&self) -> ToolCapability {
        ToolCapability::Restricted
    }

    fn is_read_only(&self) -> bool {
        self.capability() == ToolCapability::ReadOnly
    }

    /// 是否允许在同一工具批次中与其他只读工具并发执行（有状态消费型只读工具可覆写为 `false`）。
    fn is_concurrent_safe(&self) -> bool {
        self.is_read_only()
    }

    /// 执行前由工具按自身参数结构校验工作区边界，并在需要审批时构造预览。
    fn inspect(
        &self,
        input_json: &str,
        _workspace: &WorkspaceRoot,
        build_preview: bool,
    ) -> ToolInspection {
        if !build_preview {
            return ToolInspection::Safe;
        }
        ToolInspection::Preview(ApprovalPreview::Generic {
            summary: truncate_generic(&format!("{} {input_json}", self.spec().name)),
        })
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>>;

    /// 切换会话分支时的状态重置钩子（例如清空分支相关清单）；默认无操作。
    fn on_branch_switched(&self) -> BoxFuture<'_, Vec<Event>> {
        Box::pin(async { Vec::new() })
    }

    /// 会话关闭时的清理钩子（例如回收后台子进程组）；无状态工具默认无操作。
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[derive(Clone)]
struct RegisteredTool {
    spec: ToolSpec,
    capability: ToolCapability,
    concurrent_safe: bool,
    tool: Arc<dyn Tool>,
}

/// 按固定顺序维护工具列表并缓存 Schema，保持 Prompt Cache 稳定且避免查找时重复生成 JSON Schema。
#[derive(Clone, Default)]
pub struct ToolRegistry {
    entries: Vec<RegisteredTool>,
}

impl std::fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.entries.iter().map(|e| e.spec.name.as_str()).collect();
        f.debug_struct("ToolRegistry")
            .field("tools", &names)
            .finish()
    }
}

impl ToolRegistry {
    pub fn new(tools: Vec<Arc<dyn Tool>>) -> Self {
        let mut seen = HashSet::with_capacity(tools.len());
        let mut entries = Vec::with_capacity(tools.len());
        for tool in tools {
            let spec = tool.spec();
            if seen.insert(spec.name.clone()) {
                let capability = tool.capability();
                let concurrent_safe = tool.is_concurrent_safe();
                entries.push(RegisteredTool {
                    spec,
                    capability,
                    concurrent_safe,
                    tool,
                });
            }
        }
        Self { entries }
    }

    pub(crate) async fn on_branch_switched(&self) -> Vec<Event> {
        let mut events = Vec::new();
        for entry in &self.entries {
            events.extend(entry.tool.on_branch_switched().await);
        }
        events
    }

    pub(crate) async fn shutdown_all(&self) {
        for entry in &self.entries {
            entry.tool.shutdown().await;
        }
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.entries.iter().map(|e| e.spec.clone()).collect()
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.entries
            .iter()
            .find(|e| e.spec.name == name)
            .map(|e| &e.tool)
    }

    pub fn capability(&self, name: &str) -> ToolCapability {
        self.entries
            .iter()
            .find(|e| e.spec.name == name)
            .map_or(ToolCapability::Restricted, |e| e.capability)
    }

    pub fn is_read_only(&self, name: &str) -> bool {
        self.capability(name) == ToolCapability::ReadOnly
    }

    pub fn is_concurrent_safe(&self, name: &str) -> bool {
        self.entries
            .iter()
            .find(|e| e.spec.name == name)
            .is_some_and(|e| e.concurrent_safe)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

pub fn default_tools() -> ToolRegistry {
    default_tools_with_scrubbed_env(Vec::new())
}

pub(crate) fn default_tools_with_scrubbed_env(extra_scrub_vars: Vec<String>) -> ToolRegistry {
    let background = BackgroundProcessManager::default();
    ToolRegistry::new(vec![
        Arc::new(ReadTool),
        Arc::new(WriteTool),
        Arc::new(EditTool),
        Arc::new(BashTool::with_background(
            extra_scrub_vars,
            background.clone(),
        )),
        Arc::new(GlobTool),
        Arc::new(GrepTool),
        Arc::new(BashOutputTool::new(background.clone())),
        Arc::new(BashKillTool::new(background)),
        Arc::new(TodoTool::default()),
    ])
}

pub(crate) enum BoundedRead {
    NotFound,
    IsDir,
    NotRegularFile,
    TooLarge(u64),
    Binary(usize),
    IoError(String),
    Text(String),
}

pub(crate) fn read_regular_file_bounded(path: &Path, max_bytes: u64) -> BoundedRead {
    // 先用 symlink_metadata 校验为普通文件，避免打开 FIFO 时阻塞或跟随符号链接。
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return BoundedRead::NotFound,
        Err(err) => return BoundedRead::IoError(err.to_string()),
    };
    if meta.is_dir() {
        return BoundedRead::IsDir;
    }
    if !meta.file_type().is_file() {
        return BoundedRead::NotRegularFile;
    }
    if meta.len() > max_bytes {
        return BoundedRead::TooLarge(meta.len());
    }
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return BoundedRead::NotFound,
        Err(err) => return BoundedRead::IoError(err.to_string()),
    };
    let mut raw = Vec::new();
    if let Err(err) = file.take(max_bytes.saturating_add(1)).read_to_end(&mut raw) {
        return BoundedRead::IoError(err.to_string());
    }
    if raw.len() as u64 > max_bytes {
        return BoundedRead::TooLarge(raw.len() as u64);
    }
    match String::from_utf8(raw) {
        Ok(text) => BoundedRead::Text(text),
        Err(err) => BoundedRead::Binary(err.into_bytes().len()),
    }
}

pub(crate) fn render_unified_diff(
    original: &str,
    updated: &str,
    rel: &str,
    max_bytes: usize,
) -> String {
    let diff = TextDiff::configure()
        .timeout(DIFF_COMPUTE_TIMEOUT)
        .diff_lines(original, updated)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{rel}"), &format!("b/{rel}"))
        .to_string();
    truncate_diff(diff, max_bytes)
}

pub(crate) fn truncate_diff(diff: String, max_bytes: usize) -> String {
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

pub(crate) fn truncate_generic(raw: &str) -> String {
    if raw.len() <= MAX_GENERIC_PREVIEW_BYTES {
        return raw.to_owned();
    }
    let cut = raw.floor_char_boundary(MAX_GENERIC_PREVIEW_BYTES);
    format!("{}...[truncated]", &raw[..cut])
}

pub(crate) fn parse_args<T: for<'de> serde::Deserialize<'de>>(
    input_json: &str,
) -> Result<T, ToolOutput> {
    serde_json::from_str(input_json)
        .map_err(|err| ToolOutput::err(format!("invalid arguments: {err}")))
}

/// 从参数结构体派生紧凑且确定性的工具输入 JSON Schema，消除手写 JSON 字符串与结构体的漂移。
pub(crate) fn tool_input_schema_json<T: schemars::JsonSchema>() -> String {
    let mut value = schemars::schema_for!(T).to_value();
    normalize_tool_schema(&mut value);
    serde_json::to_string(&value)
        .unwrap_or_else(|_| r#"{"type":"object","additionalProperties":false}"#.to_owned())
}

fn normalize_tool_schema(value: &mut serde_json::Value) {
    let Some(root) = value.as_object_mut() else {
        return;
    };
    root.remove("$schema");
    root.remove("title");

    if let Some(props) = root
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    {
        for prop in props.values_mut() {
            normalize_property_schema(prop);
        }
    }

    if let Some(defs) = root
        .get_mut("$defs")
        .and_then(serde_json::Value::as_object_mut)
    {
        for def in defs.values_mut() {
            if let Some(def_obj) = def.as_object_mut() {
                def_obj.remove("title");
                if let Some(props) = def_obj
                    .get_mut("properties")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    for prop in props.values_mut() {
                        normalize_property_schema(prop);
                    }
                }
            }
        }
    }
}

fn normalize_property_schema(prop: &mut serde_json::Value) {
    let Some(map) = prop.as_object_mut() else {
        return;
    };
    // 移除 Rust 整数宽度 format 噪声，并将 `Option<T>` 派生的 `[T, "null"]` 收敛为单一类型以兼容严格模型端点。
    map.remove("format");
    if let Some(types) = map
        .get("type")
        .and_then(serde_json::Value::as_array)
        .filter(|arr| arr.len() == 2)
    {
        let non_null: Vec<&serde_json::Value> = types
            .iter()
            .filter(|v| v.as_str() != Some("null"))
            .collect();
        if non_null.len() == 1 {
            let collapsed = non_null[0].clone();
            map.insert("type".into(), collapsed);
        }
    }
}

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 在同父目录创建唯一临时文件，保留权限、`sync_all` 后原子 `rename`，避免截断损坏与跟随目标 symlink。
pub(crate) fn atomic_write_file(target: &Path, data: &[u8]) -> std::io::Result<()> {
    let existing_perms = match fs::symlink_metadata(target) {
        Ok(meta) if meta.is_dir() => {
            return Err(std::io::Error::new(
                ErrorKind::IsADirectory,
                "target is a directory",
            ));
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "target is not a regular file",
            ));
        }
        Ok(meta) => Some(meta.permissions()),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };

    let parent = target
        .parent()
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, "target has no parent"))?;

    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut created = None;
    for _ in 0..64 {
        let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".oops-tmp-{pid}-{nanos}-{seq}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                created = Some((file, candidate));
                break;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    let (mut file, tmp_path) = created.ok_or_else(|| {
        std::io::Error::new(
            ErrorKind::AlreadyExists,
            "failed to allocate unique temporary file",
        )
    })?;

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(data)?;
        if let Some(perms) = existing_perms {
            file.set_permissions(perms)?;
        }
        file.sync_all()?;
        Ok(())
    })();

    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDir;

    #[tokio::test]
    async fn all_default_tools_reject_unknown_argument_fields() {
        let dir = TestDir::new("tools-args");
        let ctx = dir.tool_context();

        let cases: &[(&str, &str)] = &[
            ("read", r#"{"path":"a.txt","unexpected":1}"#),
            ("write", r#"{"path":"a.txt","content":"hi","unexpected":1}"#),
            (
                "edit",
                r#"{"path":"a.txt","old_string":"a","new_string":"b","unexpected":1}"#,
            ),
            ("glob", r#"{"pattern":"*.rs","unexpected":1}"#),
            ("grep", r#"{"pattern":"foo","unexpected":1}"#),
            ("bash", r#"{"command":"echo hi","unexpected":1}"#),
            ("bash_output", r#"{"unexpected":1}"#),
            ("bash_kill", r#"{"job_id":"job-1","unexpected":1}"#),
            ("todo", r#"{"todos":[],"unexpected":1}"#),
        ];

        let registry = default_tools();
        for (name, json) in cases {
            let tool = registry.get(name).expect("default tool missing");
            let out = tool.execute(json, &ctx).await.unwrap();
            assert!(out.is_error, "{name} should reject unknown field");
            assert!(
                out.content.contains("unknown field"),
                "{name} unexpected error: {}",
                out.content
            );
        }
    }

    #[test]
    fn registry_deduplicates_duplicate_tool_names_preserving_order() {
        let registry = ToolRegistry::new(vec![
            Arc::new(ReadTool),
            Arc::new(WriteTool),
            Arc::new(ReadTool),
            Arc::new(GlobTool),
            Arc::new(WriteTool),
        ]);
        let names: Vec<String> = registry.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["read", "write", "glob"]);
    }

    #[test]
    fn capability_and_read_only_match_default_tools() {
        let registry = default_tools();
        assert_eq!(registry.capability("read"), ToolCapability::ReadOnly);
        assert_eq!(registry.capability("glob"), ToolCapability::ReadOnly);
        assert_eq!(registry.capability("grep"), ToolCapability::ReadOnly);
        assert_eq!(registry.capability("write"), ToolCapability::FileEdit);
        assert_eq!(registry.capability("edit"), ToolCapability::FileEdit);
        assert_eq!(registry.capability("bash"), ToolCapability::Restricted);
        assert_eq!(registry.capability("bash_output"), ToolCapability::ReadOnly);
        assert_eq!(registry.capability("bash_kill"), ToolCapability::Restricted);
        assert_eq!(registry.capability("todo"), ToolCapability::ReadOnly);
        assert_eq!(registry.capability("unknown"), ToolCapability::Restricted);

        assert!(registry.is_read_only("read"));
        assert!(registry.is_read_only("glob"));
        assert!(registry.is_read_only("grep"));
        assert!(registry.is_read_only("bash_output"));
        assert!(!registry.is_concurrent_safe("bash_output"));
        assert!(registry.is_read_only("todo"));
        assert!(!registry.is_concurrent_safe("todo"));
        assert!(!registry.is_read_only("write"));
        assert!(!registry.is_read_only("edit"));
        assert!(!registry.is_read_only("bash"));
        assert!(!registry.is_read_only("bash_kill"));
    }

    #[test]
    fn derived_tool_schemas_are_strict_normalized_and_bounded() {
        let registry = default_tools();
        let specs = registry.specs();
        assert_eq!(specs.len(), 9);

        let by_name = |name: &str| -> serde_json::Value {
            let spec = specs
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("missing tool spec `{name}`"));
            serde_json::from_str(&spec.input_schema_json)
                .unwrap_or_else(|err| panic!("invalid schema JSON for `{name}`: {err}"))
        };

        for spec in &specs {
            let schema = by_name(&spec.name);
            assert_eq!(schema["type"], "object", "{} type", spec.name);
            assert_eq!(
                schema["additionalProperties"], false,
                "{} additionalProperties",
                spec.name
            );
            assert!(schema.get("$schema").is_none());
            assert!(schema.get("title").is_none());
            for (field, prop) in schema["properties"].as_object().unwrap() {
                assert!(
                    prop["type"].is_string(),
                    "{}.{field} type should be single string, got {:?}",
                    spec.name,
                    prop["type"]
                );
                assert!(
                    prop["description"].as_str().is_some_and(|d| !d.is_empty()),
                    "{}.{field} should carry a non-empty description",
                    spec.name
                );
                assert!(prop.get("format").is_none());
            }
        }

        let read = by_name("read");
        assert_eq!(read["required"], serde_json::json!(["path"]));
        assert_eq!(read["properties"]["offset"]["minimum"], 1);
        assert_eq!(read["properties"]["limit"]["minimum"], 1);
        assert_eq!(read["properties"]["limit"]["maximum"], 2000);

        let write = by_name("write");
        assert_eq!(write["required"], serde_json::json!(["path", "content"]));

        let edit = by_name("edit");
        assert_eq!(edit["required"], serde_json::json!(["path"]));
        assert_eq!(edit["properties"]["replace_all"]["type"], "boolean");
        assert_eq!(edit["properties"]["edits"]["type"], "array");

        let bash = by_name("bash");
        assert_eq!(bash["required"], serde_json::json!(["command"]));
        assert_eq!(bash["properties"]["cwd"]["type"], "string");
        assert_eq!(bash["properties"]["timeout_secs"]["minimum"], 1);
        assert_eq!(bash["properties"]["timeout_secs"]["maximum"], 600);

        let glob = by_name("glob");
        assert_eq!(glob["required"], serde_json::json!(["pattern"]));

        let bash_output = by_name("bash_output");
        assert_eq!(bash_output["properties"]["job_id"]["type"], "string");

        let bash_kill = by_name("bash_kill");
        assert_eq!(bash_kill["required"], serde_json::json!(["job_id"]));

        let todo = by_name("todo");
        assert_eq!(todo["required"], serde_json::json!(["todos"]));
        assert_eq!(todo["properties"]["merge"]["type"], "boolean");
        assert_eq!(todo["properties"]["todos"]["type"], "array");

        let grep = by_name("grep");
        assert_eq!(grep["required"], serde_json::json!(["pattern"]));
        assert_eq!(grep["properties"]["case_insensitive"]["type"], "boolean");
        assert_eq!(grep["properties"]["files_only"]["type"], "boolean");
        assert_eq!(grep["properties"]["context_lines"]["maximum"], 5);
    }

    #[test]
    fn registry_computes_tool_spec_once_at_registration() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingTool {
            spec_calls: Arc<AtomicUsize>,
        }

        impl Tool for CountingTool {
            fn spec(&self) -> ToolSpec {
                self.spec_calls.fetch_add(1, Ordering::SeqCst);
                ToolSpec {
                    name: "counting".into(),
                    description: "counts spec builds".into(),
                    input_schema_json: r#"{"type":"object","additionalProperties":false}"#.into(),
                }
            }

            fn capability(&self) -> ToolCapability {
                ToolCapability::ReadOnly
            }

            fn execute<'a>(
                &'a self,
                _input_json: &'a str,
                _ctx: &'a ToolContext,
            ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
                Box::pin(async { Ok(ToolOutput::ok("ok")) })
            }
        }

        let spec_calls = Arc::new(AtomicUsize::new(0));
        let registry = ToolRegistry::new(vec![Arc::new(CountingTool {
            spec_calls: Arc::clone(&spec_calls),
        })]);
        for _ in 0..10 {
            assert!(registry.get("counting").is_some());
            assert_eq!(registry.capability("counting"), ToolCapability::ReadOnly);
            assert!(registry.is_read_only("counting"));
            assert!(registry.is_concurrent_safe("counting"));
            assert_eq!(registry.specs().len(), 1);
        }
        assert_eq!(
            spec_calls.load(Ordering::SeqCst),
            1,
            "ToolRegistry recomputed Tool::spec() on lookups"
        );
    }
}
