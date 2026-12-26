use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use oops_proto::{ApprovalPreview, OopsError, ToolSpec};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::llm::BoxFuture;
use crate::tools::bash::{kill_process_group_by_pid, scrub_sensitive_env};
use crate::tools::{
    Tool, ToolCapability, ToolContext, ToolInspection, ToolOutput, parse_args,
    tool_input_schema_json, truncate_generic,
};
use crate::workspace::WorkspaceRoot;

const MAX_ACTIVE_BACKGROUND_PROCESSES: usize = 8;
const MAX_RETAINED_PROCESSES: usize = 32;
const MAX_RING_BYTES: usize = 64 * 1024;
const PIPE_CHUNK_BYTES: usize = 4 * 1024;
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessState {
    Running,
    Exited(Option<i32>),
    Stopped,
}

impl ProcessState {
    fn label(self) -> String {
        match self {
            Self::Running => "running".to_owned(),
            Self::Exited(Some(code)) => format!("exited ({code})"),
            Self::Exited(None) => "exited (signal)".to_owned(),
            Self::Stopped => "stopped".to_owned(),
        }
    }

    fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }
}

/// 仅保留最近 `MAX_RING_BYTES` 字节的有界环形缓冲，读取后自动清空未读窗口。
#[derive(Default)]
struct UnreadRing {
    bytes: VecDeque<u8>,
    dropped: usize,
}

impl UnreadRing {
    fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if chunk.len() >= MAX_RING_BYTES {
            self.dropped = self
                .dropped
                .saturating_add(self.bytes.len())
                .saturating_add(chunk.len() - MAX_RING_BYTES);
            self.bytes.clear();
            self.bytes.extend(&chunk[chunk.len() - MAX_RING_BYTES..]);
            return;
        }
        let overflow = self
            .bytes
            .len()
            .saturating_add(chunk.len())
            .saturating_sub(MAX_RING_BYTES);
        if overflow > 0 {
            self.bytes.drain(..overflow);
            self.dropped = self.dropped.saturating_add(overflow);
        }
        self.bytes.extend(chunk);
    }

    fn take_text(&mut self) -> String {
        let dropped = std::mem::take(&mut self.dropped);
        let raw: Vec<u8> = self.bytes.drain(..).collect();
        if raw.is_empty() && dropped == 0 {
            return String::new();
        }
        let text = String::from_utf8_lossy(&raw);
        if dropped > 0 {
            format!("[... dropped {dropped} older bytes ...]\n{text}")
        } else {
            text.into_owned()
        }
    }
}

struct SharedOutput {
    state: ProcessState,
    stdout: UnreadRing,
    stderr: UnreadRing,
}

struct ManagedProcess {
    command: String,
    pid: Option<u32>,
    stop: CancellationToken,
    shared: Arc<Mutex<SharedOutput>>,
    supervisor: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct BackgroundProcessTable {
    next_seq: u64,
    processes: BTreeMap<String, ManagedProcess>,
}

/// 会话级后台进程管理器：无全局单例，会话退出时统一终止并等待所有子进程组与管道排空静默。
#[derive(Clone, Default)]
pub(crate) struct BackgroundProcessManager {
    table: Arc<Mutex<BackgroundProcessTable>>,
}

impl BackgroundProcessManager {
    pub(crate) async fn spawn(
        &self,
        command: &str,
        cwd: &Path,
        extra_scrub_vars: &[String],
    ) -> Result<(String, Option<u32>), String> {
        let mut guard = self.table.lock().await;
        let mut active = 0usize;
        for proc in guard.processes.values() {
            if proc.shared.lock().await.state.is_running() {
                active += 1;
            }
        }
        if active >= MAX_ACTIVE_BACKGROUND_PROCESSES {
            return Err(format!(
                "background process limit reached ({MAX_ACTIVE_BACKGROUND_PROCESSES} active); stop an existing process first"
            ));
        }

        let mut cmd = Command::new("bash");
        cmd.arg("-c")
            .arg(command)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        scrub_sensitive_env(
            &mut cmd,
            std::env::vars_os().map(|(k, _)| k),
            extra_scrub_vars,
        );

        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd
            .spawn()
            .map_err(|err| format!("failed to spawn background command: {err}"))?;
        let pid = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        guard.next_seq += 1;
        let id = format!("bg-{}", guard.next_seq);
        let stop = CancellationToken::new();
        let shared = Arc::new(Mutex::new(SharedOutput {
            state: ProcessState::Running,
            stdout: UnreadRing::default(),
            stderr: UnreadRing::default(),
        }));

        let supervisor = tokio::spawn(supervise_process(
            child,
            pid,
            stdout,
            stderr,
            stop.clone(),
            Arc::clone(&shared),
        ));

        guard.processes.insert(
            id.clone(),
            ManagedProcess {
                command: command.to_owned(),
                pid,
                stop,
                shared,
                supervisor: Some(supervisor),
            },
        );
        prune_finished_entries(&mut guard).await;

        Ok((id, pid))
    }

    pub(crate) async fn list(&self) -> String {
        let guard = self.table.lock().await;
        if guard.processes.is_empty() {
            return "No background processes.".to_owned();
        }
        let mut lines = Vec::with_capacity(guard.processes.len());
        for (id, proc) in &guard.processes {
            let state = proc.shared.lock().await.state.label();
            let pid_part = proc.pid.map_or(String::new(), |p| format!(" (pid {p})"));
            lines.push(format!("{id} [{state}]{pid_part}: {}", proc.command));
        }
        lines.join("\n")
    }

    pub(crate) async fn read(&self, id: &str) -> Result<String, String> {
        let shared = {
            let guard = self.table.lock().await;
            guard
                .processes
                .get(id)
                .map(|p| Arc::clone(&p.shared))
                .ok_or_else(|| format!("unknown background process `{id}`"))?
        };

        let mut out = shared.lock().await;
        let state = out.state.label();
        let stdout = out.stdout.take_text();
        let stderr = out.stderr.take_text();
        Ok(format_read_output(id, &state, &stdout, &stderr))
    }

    pub(crate) async fn stop(&self, id: &str) -> Result<String, String> {
        let (stop_token, handle, shared) = {
            let mut guard = self.table.lock().await;
            let Some(proc) = guard.processes.get_mut(id) else {
                return Err(format!("unknown background process `{id}`"));
            };
            (
                proc.stop.clone(),
                proc.supervisor.take(),
                Arc::clone(&proc.shared),
            )
        };

        let was_running = shared.lock().await.state.is_running();
        stop_token.cancel();
        if let Some(handle) = handle {
            let _ = tokio::time::timeout(STOP_WAIT_TIMEOUT, handle).await;
        }

        let mut out = shared.lock().await;
        let state = out.state.label();
        let stdout = out.stdout.take_text();
        let stderr = out.stderr.take_text();
        let header = if was_running {
            format!("stopped background process {id} [{state}]")
        } else {
            format!("background process {id} already finished [{state}]")
        };
        Ok(append_remaining_output(header, &stdout, &stderr))
    }

    /// 会话关闭时终止所有活跃后台进程组并等待监管任务退出，重复调用幂等。
    pub(crate) async fn shutdown_all(&self) {
        let entries: Vec<ManagedProcess> = {
            let mut guard = self.table.lock().await;
            std::mem::take(&mut guard.processes).into_values().collect()
        };
        for proc in entries {
            proc.stop.cancel();
            if let Some(handle) = proc.supervisor {
                let _ = tokio::time::timeout(STOP_WAIT_TIMEOUT, handle).await;
            }
        }
    }
}

async fn prune_finished_entries(table: &mut BackgroundProcessTable) {
    while table.processes.len() > MAX_RETAINED_PROCESSES {
        let mut candidate = None;
        for (id, proc) in &table.processes {
            if !proc.shared.lock().await.state.is_running() {
                candidate = Some(id.clone());
                break;
            }
        }
        match candidate {
            Some(id) => {
                table.processes.remove(&id);
            }
            None => break,
        }
    }
}

async fn supervise_process(
    mut child: tokio::process::Child,
    pid: Option<u32>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    stop: CancellationToken,
    shared: Arc<Mutex<SharedOutput>>,
) {
    let drain_stop = CancellationToken::new();
    let stdout_task =
        stdout.map(|r| tokio::spawn(drain_pipe(r, Arc::clone(&shared), true, drain_stop.clone())));
    let stderr_task = stderr.map(|r| {
        tokio::spawn(drain_pipe(
            r,
            Arc::clone(&shared),
            false,
            drain_stop.clone(),
        ))
    });

    enum Outcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        Stopped,
    }

    let outcome = tokio::select! {
        status = child.wait() => Outcome::Exited(status),
        _ = stop.cancelled() => Outcome::Stopped,
    };

    let final_state = match outcome {
        Outcome::Stopped => {
            if let Some(pid) = pid {
                kill_process_group_by_pid(pid).await;
            }
            let _ = child.kill().await;
            let _ = tokio::time::timeout(STOP_WAIT_TIMEOUT, child.wait()).await;
            ProcessState::Stopped
        }
        Outcome::Exited(Ok(status)) => ProcessState::Exited(status.code()),
        Outcome::Exited(Err(_)) => ProcessState::Exited(None),
    };

    // 子进程结束后短宽限排空剩余管道输出，随后强制终止滞留读取任务。
    let grace = Duration::from_millis(150);
    if let Some(mut task) = stdout_task
        && tokio::time::timeout(grace, &mut task).await.is_err()
    {
        drain_stop.cancel();
        if let Some(pid) = pid {
            kill_process_group_by_pid(pid).await;
        }
        task.abort();
        let _ = task.await;
    }
    if let Some(mut task) = stderr_task
        && tokio::time::timeout(grace, &mut task).await.is_err()
    {
        drain_stop.cancel();
        if let Some(pid) = pid {
            kill_process_group_by_pid(pid).await;
        }
        task.abort();
        let _ = task.await;
    }

    shared.lock().await.state = final_state;
}

async fn drain_pipe<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    shared: Arc<Mutex<SharedOutput>>,
    is_stdout: bool,
    stop: CancellationToken,
) {
    let mut chunk = [0u8; PIPE_CHUNK_BYTES];
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            res = reader.read(&mut chunk) => match res {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut guard = shared.lock().await;
                    if is_stdout {
                        guard.stdout.push(&chunk[..n]);
                    } else {
                        guard.stderr.push(&chunk[..n]);
                    }
                }
            }
        }
    }
}

fn format_read_output(id: &str, state: &str, stdout: &str, stderr: &str) -> String {
    let header = format!("{id} [{state}]");
    let combined = append_remaining_output(header, stdout, stderr);
    if stdout.is_empty() && stderr.is_empty() {
        format!("{combined}\n(no new output)")
    } else {
        combined
    }
}

fn append_remaining_output(mut header: String, stdout: &str, stderr: &str) -> String {
    if !stdout.is_empty() {
        header.push('\n');
        header.push_str(stdout.trim_end_matches('\n'));
    }
    if !stderr.is_empty() {
        header.push_str("\n[stderr]\n");
        header.push_str(stderr.trim_end_matches('\n'));
    }
    header
}

pub(crate) struct ReadBackgroundProcessTool {
    manager: BackgroundProcessManager,
}

impl ReadBackgroundProcessTool {
    pub(crate) fn new(manager: BackgroundProcessManager) -> Self {
        Self { manager }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadBackgroundProcessArgs {
    #[serde(default)]
    #[schemars(
        description = "Background process id returned by bash(background=true). Omit to list all retained processes."
    )]
    process_id: Option<String>,
}

impl Tool for ReadBackgroundProcessTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_background_process".into(),
            description: "List background processes started by bash(background=true) or read new stdout/stderr output for a specific process_id."
                .into(),
            input_schema_json: tool_input_schema_json::<ReadBackgroundProcessArgs>(),
        }
    }

    fn capability(&self) -> ToolCapability {
        ToolCapability::ReadOnly
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        _ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        Box::pin(async move {
            let args: ReadBackgroundProcessArgs = match parse_args(input_json) {
                Ok(a) => a,
                Err(out) => return Ok(out),
            };
            let Some(id) = args
                .process_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Ok(ToolOutput::ok(self.manager.list().await));
            };
            match self.manager.read(id).await {
                Ok(text) => Ok(ToolOutput::ok(text)),
                Err(msg) => Ok(ToolOutput::err(msg)),
            }
        })
    }
}

pub(crate) struct StopBackgroundProcessTool {
    manager: BackgroundProcessManager,
}

impl StopBackgroundProcessTool {
    pub(crate) fn new(manager: BackgroundProcessManager) -> Self {
        Self { manager }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StopBackgroundProcessArgs {
    #[schemars(description = "Background process id returned by bash(background=true).")]
    process_id: String,
}

impl Tool for StopBackgroundProcessTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "stop_background_process".into(),
            description: "Stop a background process group started by bash(background=true) and return any remaining output."
                .into(),
            input_schema_json: tool_input_schema_json::<StopBackgroundProcessArgs>(),
        }
    }

    fn capability(&self) -> ToolCapability {
        ToolCapability::Restricted
    }

    fn inspect(
        &self,
        input_json: &str,
        _workspace: &WorkspaceRoot,
        build_preview: bool,
    ) -> ToolInspection {
        if !build_preview {
            return ToolInspection::Safe;
        }
        match serde_json::from_str::<StopBackgroundProcessArgs>(input_json) {
            Ok(args) => ToolInspection::Preview(ApprovalPreview::Generic {
                summary: format!("stop background process {}", args.process_id.trim()),
            }),
            Err(_) => ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(input_json),
            }),
        }
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        _ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        Box::pin(async move {
            let args: StopBackgroundProcessArgs = match parse_args(input_json) {
                Ok(a) => a,
                Err(out) => return Ok(out),
            };
            let id = args.process_id.trim();
            if id.is_empty() {
                return Ok(ToolOutput::err("process_id must not be empty"));
            }
            match self.manager.stop(id).await {
                Ok(text) => Ok(ToolOutput::ok(text)),
                Err(msg) => Ok(ToolOutput::err(msg)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_support::TestDir;
    use crate::tools::bash::BashTool;

    #[tokio::test]
    async fn background_process_lifecycle_read_stop_and_idempotent_repeat() {
        let dir = TestDir::new("bg-lifecycle");
        let ctx = dir.tool_context();
        let manager = BackgroundProcessManager::default();
        let bash = BashTool::with_background(Vec::new(), manager.clone());
        let read_tool = ReadBackgroundProcessTool::new(manager.clone());
        let stop_tool = StopBackgroundProcessTool::new(manager.clone());

        let pid_file = dir.join("srv.pid");
        let cmd = format!(
            "echo boot-ready; sleep 30 & echo $! > {}; wait",
            pid_file.display()
        );
        let started = bash
            .execute(
                &serde_json::json!({ "command": cmd, "background": true }).to_string(),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!started.is_error, "unexpected error: {}", started.content);
        assert!(started.content.contains("bg-1"));

        let list = read_tool.execute("{}", &ctx).await.unwrap();
        assert!(!list.is_error);
        assert!(list.content.contains("bg-1 [running]"));

        // 等待子进程输出就绪，避免脆弱固定长 sleep。
        let mut saw_boot = false;
        for _ in 0..40 {
            let poll = read_tool
                .execute(r#"{"process_id":"bg-1"}"#, &ctx)
                .await
                .unwrap();
            if poll.content.contains("boot-ready") {
                saw_boot = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(saw_boot, "expected incremental stdout from bg-1");

        // 第二次读取应返回无新增输出（增量窗口已消费）。
        let empty = read_tool
            .execute(r#"{"process_id":"bg-1"}"#, &ctx)
            .await
            .unwrap();
        assert!(empty.content.contains("(no new output)"));

        let stopped = stop_tool
            .execute(r#"{"process_id":"bg-1"}"#, &ctx)
            .await
            .unwrap();
        assert!(!stopped.is_error);
        assert!(stopped.content.contains("stopped background process bg-1"));

        // 重复 stop 必须幂等。
        let repeat = stop_tool
            .execute(r#"{"process_id":"bg-1"}"#, &ctx)
            .await
            .unwrap();
        assert!(!repeat.is_error);
        assert!(repeat.content.contains("already finished"));

        if let Ok(pid_str) = fs::read_to_string(&pid_file)
            && let Ok(pid) = pid_str.trim().parse::<u32>()
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let alive = Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false);
            assert!(!alive, "grandchild pid {pid} should be killed on stop");
        }
    }

    #[tokio::test]
    async fn shutdown_all_kills_running_background_processes_idempotently() {
        let dir = TestDir::new("bg-shutdown");
        let ctx = dir.tool_context();
        let manager = BackgroundProcessManager::default();
        let bash = BashTool::with_background(Vec::new(), manager.clone());

        let pid_file = dir.join("bg.pid");
        let cmd = format!("echo $$ > {}; sleep 30", pid_file.display());
        let started = bash
            .execute(
                &serde_json::json!({ "command": cmd, "background": true }).to_string(),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!started.is_error);

        for _ in 0..40 {
            if pid_file.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pid: u32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        manager.shutdown_all().await;
        manager.shutdown_all().await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        let alive = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(
            !alive,
            "background pid {pid} must be terminated on shutdown"
        );
    }

    #[tokio::test]
    async fn unknown_process_id_returns_tool_error() {
        let dir = TestDir::new("bg-missing");
        let ctx = dir.tool_context();
        let manager = BackgroundProcessManager::default();
        let read_tool = ReadBackgroundProcessTool::new(manager.clone());
        let stop_tool = StopBackgroundProcessTool::new(manager);

        let r = read_tool
            .execute(r#"{"process_id":"bg-999"}"#, &ctx)
            .await
            .unwrap();
        assert!(r.is_error);
        assert!(r.content.contains("unknown background process"));

        let s = stop_tool
            .execute(r#"{"process_id":"bg-999"}"#, &ctx)
            .await
            .unwrap();
        assert!(s.is_error);
        assert!(s.content.contains("unknown background process"));
    }
}
