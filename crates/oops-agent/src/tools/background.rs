use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use oops_proto::{ApprovalPreview, OopsError, ToolSpec};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::llm::BoxFuture;
use crate::tools::bash::{
    kill_process_group_by_pid, scrub_sensitive_env, trim_leading_utf8_continuations,
    trim_trailing_incomplete_utf8,
};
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

    fn take_text(&mut self, stream_finished: bool) -> String {
        if self.bytes.is_empty() && self.dropped == 0 {
            return String::new();
        }
        let mut dropped = std::mem::take(&mut self.dropped);
        let contiguous: &[u8] = self.bytes.make_contiguous();
        let after_lead = if dropped > 0 {
            let trimmed = trim_leading_utf8_continuations(contiguous);
            dropped = dropped.saturating_add(contiguous.len() - trimmed.len());
            trimmed
        } else {
            contiguous
        };
        let valid = if stream_finished {
            after_lead
        } else {
            trim_trailing_incomplete_utf8(after_lead)
        };
        let lead_skip = contiguous.len() - after_lead.len();
        let consume_len = lead_skip + valid.len();
        let text = String::from_utf8_lossy(valid).into_owned();
        self.bytes.drain(..consume_len);

        if text.is_empty() && dropped == 0 {
            return String::new();
        }
        if dropped > 0 {
            format!("[... dropped {dropped} older bytes ...]\n{text}")
        } else {
            text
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

pub(crate) enum AdoptOutcome {
    Adopted {
        id: String,
        pid: Option<u32>,
    },
    LimitReached {
        child: tokio::process::Child,
        reason: String,
    },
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
        if count_active_processes(&guard).await >= MAX_ACTIVE_BACKGROUND_PROCESSES {
            return Err(format!(
                "background job limit reached ({MAX_ACTIVE_BACKGROUND_PROCESSES} active); kill an existing job first"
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

        let (id, evicted_pids) =
            insert_managed_process(&mut guard, command, child, pid, stdout, stderr).await;
        drop(guard);
        for evicted_pid in evicted_pids {
            kill_process_group_by_pid(evicted_pid).await;
        }

        Ok((id, pid))
    }

    /// 接管已在独立进程组中运行的前台子进程及剩余管道；若活跃槽位已满则交还 `child` 由调用方终止。
    pub(crate) async fn adopt(
        &self,
        command: &str,
        child: tokio::process::Child,
        pid: Option<u32>,
        stdout: Option<tokio::process::ChildStdout>,
        stderr: Option<tokio::process::ChildStderr>,
    ) -> AdoptOutcome {
        let mut guard = self.table.lock().await;
        if count_active_processes(&guard).await >= MAX_ACTIVE_BACKGROUND_PROCESSES {
            return AdoptOutcome::LimitReached {
                child,
                reason: format!(
                    "background job limit reached ({MAX_ACTIVE_BACKGROUND_PROCESSES} active); kill an existing job first"
                ),
            };
        }

        let (id, evicted_pids) =
            insert_managed_process(&mut guard, command, child, pid, stdout, stderr).await;
        drop(guard);
        for evicted_pid in evicted_pids {
            kill_process_group_by_pid(evicted_pid).await;
        }

        AdoptOutcome::Adopted { id, pid }
    }

    pub(crate) async fn list(&self) -> String {
        let guard = self.table.lock().await;
        if guard.processes.is_empty() {
            return "No background jobs.".to_owned();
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
                .ok_or_else(|| format!("unknown background job `{id}`"))?
        };

        let mut out = shared.lock().await;
        let finished = !out.state.is_running();
        let state = out.state.label();
        let stdout = out.stdout.take_text(finished);
        let stderr = out.stderr.take_text(finished);
        Ok(format_read_output(id, &state, &stdout, &stderr))
    }

    pub(crate) async fn stop(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Result<String, String>, OopsError> {
        let (pid, stop_token, handle, shared) = {
            let mut guard = self.table.lock().await;
            let Some(proc) = guard.processes.get_mut(id) else {
                return Ok(Err(format!("unknown background job `{id}`")));
            };
            (
                proc.pid,
                proc.stop.clone(),
                proc.supervisor.take(),
                Arc::clone(&proc.shared),
            )
        };

        let was_running = shared.lock().await.state.is_running();
        stop_token.cancel();
        if let Some(mut handle) = handle {
            let wait_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    if let Some(proc) = self.table.lock().await.processes.get_mut(id)
                        && proc.supervisor.is_none()
                    {
                        proc.supervisor = Some(handle);
                    }
                    return Err(OopsError::Cancelled);
                }
                res = tokio::time::timeout(STOP_WAIT_TIMEOUT, &mut handle) => res,
            };
            if wait_res.is_err() {
                handle.abort();
                let _ = handle.await;
                shared.lock().await.state = ProcessState::Stopped;
            }
        }
        // 即便顶层 bash 已退出，也强制清理同进程组内可能残留的后台孙守护进程。
        if let Some(pid) = pid {
            kill_process_group_by_pid(pid).await;
        }

        let mut out = shared.lock().await;
        let state = out.state.label();
        let stdout = out.stdout.take_text(true);
        let stderr = out.stderr.take_text(true);
        let header = if was_running {
            format!("killed background job {id} [{state}]")
        } else {
            format!("background job {id} already finished [{state}]")
        };
        Ok(Ok(append_remaining_output(header, &stdout, &stderr)))
    }

    /// 会话关闭时并发终止所有活跃与已退出条目的后台进程组并等待监管任务退出，重复调用幂等。
    pub(crate) async fn shutdown_all(&self) {
        let entries: Vec<ManagedProcess> = {
            let mut guard = self.table.lock().await;
            std::mem::take(&mut guard.processes).into_values().collect()
        };
        for proc in &entries {
            proc.stop.cancel();
        }
        join_all(entries.into_iter().map(|proc| async move {
            if let Some(mut handle) = proc.supervisor
                && tokio::time::timeout(STOP_WAIT_TIMEOUT, &mut handle)
                    .await
                    .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
            if let Some(pid) = proc.pid {
                kill_process_group_by_pid(pid).await;
            }
        }))
        .await;
    }
}

async fn count_active_processes(table: &BackgroundProcessTable) -> usize {
    let mut active = 0usize;
    for proc in table.processes.values() {
        if proc.shared.lock().await.state.is_running() {
            active += 1;
        }
    }
    active
}

async fn insert_managed_process(
    table: &mut BackgroundProcessTable,
    command: &str,
    child: tokio::process::Child,
    pid: Option<u32>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
) -> (String, Vec<u32>) {
    table.next_seq += 1;
    let id = format!("job-{}", table.next_seq);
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

    table.processes.insert(
        id.clone(),
        ManagedProcess {
            command: command.to_owned(),
            pid,
            stop,
            shared,
            supervisor: Some(supervisor),
        },
    );
    let evicted_pids = prune_finished_entries(table).await;
    (id, evicted_pids)
}

async fn prune_finished_entries(table: &mut BackgroundProcessTable) -> Vec<u32> {
    let mut evicted_pids = Vec::new();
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
                if let Some(removed) = table.processes.remove(&id)
                    && let Some(pid) = removed.pid
                {
                    evicted_pids.push(pid);
                }
            }
            None => break,
        }
    }
    evicted_pids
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

    // 子进程结束后并发短宽限排空剩余管道输出，随后强制终止滞留读取任务与残余进程组。
    let grace = Duration::from_millis(150);
    let (out_timed_out, err_timed_out) = tokio::join!(
        await_pipe_drain(stdout_task, grace),
        await_pipe_drain(stderr_task, grace),
    );
    if out_timed_out || err_timed_out {
        drain_stop.cancel();
        if let Some(pid) = pid {
            kill_process_group_by_pid(pid).await;
        }
    }

    shared.lock().await.state = final_state;
}

async fn await_pipe_drain(mut task: Option<JoinHandle<()>>, grace: Duration) -> bool {
    let Some(ref mut handle) = task else {
        return false;
    };
    if tokio::time::timeout(grace, &mut *handle).await.is_err() {
        handle.abort();
        let _ = handle.await;
        return true;
    }
    false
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

pub(crate) struct BashOutputTool {
    manager: BackgroundProcessManager,
}

impl BashOutputTool {
    pub(crate) fn new(manager: BackgroundProcessManager) -> Self {
        Self { manager }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BashOutputArgs {
    #[serde(default)]
    #[schemars(
        description = "Background job id returned by bash (e.g. 'job-1'). Omit to list all retained jobs."
    )]
    job_id: Option<String>,
}

impl Tool for BashOutputTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash_output".into(),
            description: "List background jobs retained by bash or read new stdout/stderr output for a specific job_id."
                .into(),
            input_schema_json: tool_input_schema_json::<BashOutputArgs>(),
        }
    }

    fn capability(&self) -> ToolCapability {
        ToolCapability::ReadOnly
    }

    fn is_concurrent_safe(&self) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        _ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        Box::pin(async move {
            let args: BashOutputArgs = match parse_args(input_json) {
                Ok(a) => a,
                Err(out) => return Ok(out),
            };
            let Some(id) = args
                .job_id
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

pub(crate) struct BashKillTool {
    manager: BackgroundProcessManager,
}

impl BashKillTool {
    pub(crate) fn new(manager: BackgroundProcessManager) -> Self {
        Self { manager }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BashKillArgs {
    #[schemars(description = "Background job id returned by bash (e.g. 'job-1').")]
    job_id: String,
}

impl Tool for BashKillTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash_kill".into(),
            description:
                "Kill a background job process group retained by bash and return any remaining output."
                    .into(),
            input_schema_json: tool_input_schema_json::<BashKillArgs>(),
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
        match serde_json::from_str::<BashKillArgs>(input_json) {
            Ok(args) => ToolInspection::Preview(ApprovalPreview::Generic {
                summary: format!("kill background job {}", args.job_id.trim()),
            }),
            Err(_) => ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(input_json),
            }),
        }
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        Box::pin(async move {
            let args: BashKillArgs = match parse_args(input_json) {
                Ok(a) => a,
                Err(out) => return Ok(out),
            };
            let id = args.job_id.trim();
            if id.is_empty() {
                return Ok(ToolOutput::err("job_id must not be empty"));
            }
            match self.manager.stop(id, &ctx.cancel).await? {
                Ok(text) => Ok(ToolOutput::ok(text)),
                Err(msg) => Ok(ToolOutput::err(msg)),
            }
        })
    }
}

#[cfg(test)]
#[path = "background_tests.rs"]
mod tests;
