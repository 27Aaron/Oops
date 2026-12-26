use std::collections::VecDeque;
use std::ffi::OsString;
use std::process::Stdio;
use std::time::Duration;

use oops_proto::{ApprovalPreview, OopsError, ToolSpec};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::llm::BoxFuture;
use crate::tools::background::BackgroundProcessManager;
use crate::tools::spill::{AsyncSpillWriter, SpillReport};
use crate::tools::{
    Tool, ToolCapability, ToolContext, ToolInspection, ToolOutput, parse_args,
    tool_input_schema_json, truncate_generic,
};
use crate::workspace::WorkspaceRoot;

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 600;
const MAX_OUTPUT_BYTES: usize = 32 * 1024;
const DRAIN_CHUNK_BYTES: usize = 8 * 1024;
const DRAIN_GRACE_AFTER_EXIT: Duration = Duration::from_millis(250);
const DRAIN_GRACE_AFTER_KILL: Duration = Duration::from_millis(200);
const DRAIN_ABORT_GRACE: Duration = Duration::from_millis(50);
const KILL_CMD_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct BashTool {
    extra_scrub_vars: Vec<String>,
    background: BackgroundProcessManager,
}

impl BashTool {
    pub(crate) fn with_background(
        extra_scrub_vars: Vec<String>,
        background: BackgroundProcessManager,
    ) -> Self {
        Self {
            extra_scrub_vars,
            background,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BashArgs {
    #[schemars(description = "Shell command to execute via bash -c.")]
    command: String,
    #[serde(default)]
    #[schemars(description = "Optional working directory inside the workspace.")]
    workdir: Option<String>,
    #[serde(default)]
    #[schemars(
        range(min = 1, max = 600),
        description = "Timeout in seconds (default 120; ignored when background is true)."
    )]
    timeout_secs: Option<u64>,
    #[serde(default)]
    #[schemars(
        description = "Run command in the background and return a process_id immediately (default false)."
    )]
    background: bool,
}

impl Tool for BashTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "Execute a shell command inside the workspace with timeout and output limits, or start a background process when background is true."
                .into(),
            input_schema_json: tool_input_schema_json::<BashArgs>(),
        }
    }

    fn capability(&self) -> ToolCapability {
        ToolCapability::Restricted
    }

    fn inspect(
        &self,
        input_json: &str,
        workspace: &WorkspaceRoot,
        build_preview: bool,
    ) -> ToolInspection {
        match serde_json::from_str::<BashArgs>(input_json) {
            Ok(args) => {
                if let Some(ref workdir) = args.workdir
                    && let Err(OopsError::PermissionDenied(reason)) =
                        workspace.resolve_existing(workdir)
                {
                    return ToolInspection::WorkspaceEscape(reason);
                }
                if !build_preview {
                    return ToolInspection::Safe;
                }
                let command = if args.background {
                    format!("[background] {}", args.command)
                } else {
                    args.command
                };
                ToolInspection::Preview(ApprovalPreview::Command {
                    command,
                    workdir: args.workdir,
                })
            }
            Err(_) => {
                if build_preview {
                    ToolInspection::Preview(ApprovalPreview::Generic {
                        summary: truncate_generic(input_json),
                    })
                } else {
                    ToolInspection::Safe
                }
            }
        }
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        Box::pin(async move {
            let args: BashArgs = match parse_args(input_json) {
                Ok(a) => a,
                Err(out) => return Ok(out),
            };
            if args.command.trim().is_empty() {
                return Ok(ToolOutput::err("command must not be empty"));
            }

            let cwd = match args.workdir {
                Some(dir) => {
                    let ws = ctx.workspace.clone();
                    let resolved = tokio::task::spawn_blocking(move || {
                        ws.resolve_existing(&dir).map(|p| (p.is_dir(), p, dir))
                    })
                    .await
                    .map_err(|err| OopsError::Internal(format!("workdir task panicked: {err}")))?;
                    match resolved {
                        Ok((true, p, _)) => p,
                        Ok((false, _, dir)) => {
                            return Ok(ToolOutput::err(format!(
                                "workdir `{dir}` is not a directory"
                            )));
                        }
                        Err(err) => return Ok(ToolOutput::err(err.to_string())),
                    }
                }
                None => ctx.workspace.path().to_path_buf(),
            };

            if args.background {
                return match self
                    .background
                    .spawn(&args.command, &cwd, &self.extra_scrub_vars)
                    .await
                {
                    Ok((id, pid)) => {
                        let pid_info = pid.map_or(String::new(), |p| format!(" (pid {p})"));
                        Ok(ToolOutput::ok(format!(
                            "started background process {id}{pid_info}\nUse read_background_process to inspect output and stop_background_process to terminate it."
                        )))
                    }
                    Err(msg) => Ok(ToolOutput::err(msg)),
                };
            }

            let timeout = Duration::from_secs(
                args.timeout_secs
                    .unwrap_or(DEFAULT_TIMEOUT_SECS)
                    .clamp(1, MAX_TIMEOUT_SECS),
            );

            run_command(&args.command, &cwd, timeout, &self.extra_scrub_vars, ctx).await
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.background.shutdown_all().await;
        })
    }
}

async fn run_command(
    command: &str,
    cwd: &std::path::Path,
    timeout: Duration,
    extra_scrub_vars: &[String],
    ctx: &ToolContext,
) -> Result<ToolOutput, OopsError> {
    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    // 清理父进程敏感环境变量（含用户自定义 api_key_env），防止泄露到命令输出或会话日志。
    scrub_sensitive_env(
        &mut cmd,
        std::env::vars_os().map(|(k, _)| k),
        extra_scrub_vars,
    );

    // 放入独立进程组，以便超时或取消时终止整棵子进程树。
    #[cfg(unix)]
    cmd.process_group(0);

    let started = tokio::time::Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => return Ok(ToolOutput::err(format!("failed to spawn bash: {err}"))),
    };
    let child_pid = child.id();

    let drain_stop = CancellationToken::new();
    let mut stdout_task = child.stdout.take().map(|r| {
        spawn_drain(
            r,
            drain_stop.clone(),
            ctx.cancel.clone(),
            ctx.workspace.clone(),
            "bash-stdout",
        )
    });
    let mut stderr_task = child.stderr.take().map(|r| {
        spawn_drain(
            r,
            drain_stop.clone(),
            ctx.cancel.clone(),
            ctx.workspace.clone(),
            "bash-stderr",
        )
    });

    enum WaitOutcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        TimedOut,
        Cancelled,
    }

    let outcome = tokio::select! {
        status = child.wait() => WaitOutcome::Exited(status),
        _ = tokio::time::sleep(timeout) => WaitOutcome::TimedOut,
        _ = ctx.cancel.cancelled() => WaitOutcome::Cancelled,
    };

    match outcome {
        WaitOutcome::Cancelled => {
            kill_process_group(child_pid, &mut child).await;
            abort_if_some(&mut stdout_task);
            abort_if_some(&mut stderr_task);
            Err(OopsError::Cancelled)
        }
        WaitOutcome::TimedOut => {
            kill_process_group(child_pid, &mut child).await;
            let body = collect_output_bounded(
                stdout_task,
                stderr_task,
                drain_stop,
                child_pid,
                DRAIN_GRACE_AFTER_KILL,
                &ctx.cancel,
            )
            .await?;
            let msg = if body.is_empty() {
                format!("command timed out after {}s", timeout.as_secs())
            } else {
                format!("command timed out after {}s\n{body}", timeout.as_secs())
            };
            Ok(ToolOutput::err(msg))
        }
        WaitOutcome::Exited(status_res) => {
            let status = match status_res {
                Ok(s) => s,
                Err(err) => {
                    abort_if_some(&mut stdout_task);
                    abort_if_some(&mut stderr_task);
                    return Ok(ToolOutput::err(format!("failed waiting on command: {err}")));
                }
            };
            let grace = timeout
                .saturating_sub(started.elapsed())
                .min(DRAIN_GRACE_AFTER_EXIT);
            let truncated = collect_output_bounded(
                stdout_task,
                stderr_task,
                drain_stop,
                child_pid,
                grace,
                &ctx.cancel,
            )
            .await?;
            if status.success() {
                Ok(ToolOutput::ok(truncated))
            } else {
                let code = status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_owned());
                let msg = if truncated.is_empty() {
                    format!("exit code {code}")
                } else {
                    format!("exit code {code}\n{truncated}")
                };
                Ok(ToolOutput::err(msg))
            }
        }
    }
}

pub(super) fn scrub_sensitive_env(
    cmd: &mut Command,
    keys: impl IntoIterator<Item = OsString>,
    extra_scrub_vars: &[String],
) {
    for key in keys {
        if key.to_str().is_some_and(|name| {
            is_sensitive_env_key(name)
                || extra_scrub_vars
                    .iter()
                    .any(|extra| extra.eq_ignore_ascii_case(name))
        }) {
            cmd.env_remove(&key);
        }
    }
}

fn is_sensitive_env_key(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper == "API_KEY"
        || upper == "SECRET"
        || upper == "TOKEN"
        || upper == "PASSWORD"
        || upper == "PASSWD"
        || upper.ends_with("_API_KEY")
        || upper.contains("_API_KEY_")
        || upper.ends_with("_APIKEY")
        || upper.contains("SECRET")
        || upper.ends_with("_TOKEN")
        || upper.contains("_TOKEN_")
        || upper.ends_with("_PASSWORD")
        || upper.contains("_PASSWORD_")
        || upper.ends_with("_PASSWD")
        || upper.contains("CREDENTIAL")
        || upper.contains("PRIVATE_KEY")
        || upper.ends_with("_AUTH_KEY")
}

/// 有界头尾缓冲，内存占用恒为 O(`max_bytes`)。
#[derive(Default)]
struct BoundedHeadTail {
    head_cap: usize,
    tail_cap: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted_bytes: usize,
}

impl BoundedHeadTail {
    fn new(max_bytes: usize) -> Self {
        let head_cap = max_bytes / 2;
        let tail_cap = max_bytes.saturating_sub(head_cap);
        Self {
            head_cap,
            tail_cap,
            head: Vec::new(),
            tail: VecDeque::new(),
            omitted_bytes: 0,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        let head_rem = self.head_cap.saturating_sub(self.head.len());
        let to_head = chunk.len().min(head_rem);
        self.head.extend_from_slice(&chunk[..to_head]);
        let rest = &chunk[to_head..];
        if rest.is_empty() {
            return;
        }

        if self.tail_cap == 0 {
            self.omitted_bytes = self.omitted_bytes.saturating_add(rest.len());
            return;
        }

        if rest.len() >= self.tail_cap {
            let dropped = self.tail.len().saturating_add(rest.len() - self.tail_cap);
            self.omitted_bytes = self.omitted_bytes.saturating_add(dropped);
            self.tail.clear();
            self.tail.extend(&rest[rest.len() - self.tail_cap..]);
        } else {
            let overflow = self
                .tail
                .len()
                .saturating_add(rest.len())
                .saturating_sub(self.tail_cap);
            if overflow > 0 {
                self.tail.drain(..overflow);
                self.omitted_bytes = self.omitted_bytes.saturating_add(overflow);
            }
            self.tail.extend(rest);
        }
    }

    fn is_empty(&self) -> bool {
        self.head.is_empty() && self.tail.is_empty()
    }

    fn stored_bytes(&self) -> usize {
        self.head.len() + self.tail.len()
    }

    fn snapshot_bytes(&self) -> Vec<u8> {
        let mut combined = Vec::with_capacity(self.stored_bytes());
        combined.extend_from_slice(&self.head);
        combined.extend(self.tail.iter().copied());
        combined
    }

    fn into_string_with_limit(self, max_bytes: usize) -> String {
        if self.omitted_bytes == 0 {
            let mut combined = self.head;
            combined.extend(self.tail);
            let text = String::from_utf8_lossy(&combined);
            return truncate_head_tail(&text, max_bytes);
        }

        let head_limit = (max_bytes / 2).min(self.head.len());
        let tail_limit = max_bytes.saturating_sub(head_limit).min(self.tail.len());

        let mut omitted = self.omitted_bytes;
        let head_slice = &self.head[..head_limit];
        omitted = omitted.saturating_add(self.head.len() - head_limit);
        let head_valid = trim_trailing_incomplete_utf8(head_slice);
        omitted = omitted.saturating_add(head_slice.len() - head_valid.len());

        let tail_vec: Vec<u8> = self.tail.into();
        let tail_drop = tail_vec.len().saturating_sub(tail_limit);
        omitted = omitted.saturating_add(tail_drop);
        let tail_slice = &tail_vec[tail_drop..];
        let tail_valid = trim_leading_utf8_continuations(tail_slice);
        omitted = omitted.saturating_add(tail_slice.len() - tail_valid.len());

        format!(
            "{}\n[... omitted {omitted} bytes ...]\n{}",
            String::from_utf8_lossy(head_valid),
            String::from_utf8_lossy(tail_valid),
        )
    }
}

pub(super) fn trim_trailing_incomplete_utf8(bytes: &[u8]) -> &[u8] {
    if bytes.is_empty() {
        return bytes;
    }
    let last = bytes[bytes.len() - 1];
    if last < 0x80 {
        return bytes;
    }
    let max_back = bytes.len().min(4);
    for back in 1..=max_back {
        let idx = bytes.len() - back;
        let b = bytes[idx];
        if (b & 0xC0) == 0x80 {
            continue;
        }
        let expected = if (b & 0xE0) == 0xC0 {
            2
        } else if (b & 0xF0) == 0xE0 {
            3
        } else if (b & 0xF8) == 0xF0 {
            4
        } else {
            return bytes;
        };
        return if back < expected {
            &bytes[..idx]
        } else {
            bytes
        };
    }
    bytes
}

pub(super) fn trim_leading_utf8_continuations(bytes: &[u8]) -> &[u8] {
    let mut skip = 0usize;
    while skip < bytes.len().min(3) && (bytes[skip] & 0xC0) == 0x80 {
        skip += 1;
    }
    &bytes[skip..]
}

struct DrainedStream {
    buf: BoundedHeadTail,
    spill: Option<SpillReport>,
}

impl DrainedStream {
    fn empty() -> Self {
        Self {
            buf: BoundedHeadTail::new(MAX_OUTPUT_BYTES),
            spill: None,
        }
    }
}

fn spawn_drain<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    stop: CancellationToken,
    cancel: CancellationToken,
    workspace: WorkspaceRoot,
    prefix: &'static str,
) -> tokio::task::JoinHandle<DrainedStream> {
    tokio::spawn(async move {
        let mut buf = BoundedHeadTail::new(MAX_OUTPUT_BYTES);
        let mut spill_writer: Option<AsyncSpillWriter> = None;
        let mut chunk = [0u8; DRAIN_CHUNK_BYTES];
        loop {
            tokio::select! {
                // 管道持续输出时优先响应停止或取消信号。
                biased;
                _ = cancel.cancelled() => break,
                _ = stop.cancelled() => break,
                res = reader.read(&mut chunk) => match res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if spill_writer.is_none()
                            && buf.omitted_bytes == 0
                            && buf.stored_bytes().saturating_add(n) > MAX_OUTPUT_BYTES
                        {
                            spill_writer = Some(AsyncSpillWriter::start(
                                workspace.clone(),
                                prefix,
                                buf.snapshot_bytes(),
                            ));
                        }
                        if let Some(writer) = spill_writer.as_mut() {
                            writer.write_chunk(chunk[..n].to_vec()).await;
                        }
                        buf.push(&chunk[..n]);
                    }
                },
            }
        }
        let spill = match spill_writer {
            Some(writer) if cancel.is_cancelled() => {
                writer.abort().await;
                None
            }
            Some(writer) => writer.finish().await,
            None => None,
        };
        DrainedStream { buf, spill }
    })
}

async fn await_join_opt(
    slot: &mut Option<tokio::task::JoinHandle<DrainedStream>>,
) -> DrainedStream {
    match slot.as_mut() {
        Some(handle) => handle.await.unwrap_or_else(|_| DrainedStream::empty()),
        None => std::future::pending().await,
    }
}

fn abort_if_some(slot: &mut Option<tokio::task::JoinHandle<DrainedStream>>) {
    if let Some(handle) = slot.take() {
        handle.abort();
    }
}

async fn finish_or_abort(
    slot: &mut Option<tokio::task::JoinHandle<DrainedStream>>,
) -> Option<DrainedStream> {
    let mut handle = slot.take()?;
    match tokio::time::timeout(DRAIN_ABORT_GRACE, &mut handle).await {
        Ok(Ok(stream)) => Some(stream),
        _ => {
            handle.abort();
            None
        }
    }
}

async fn collect_output_bounded(
    mut stdout_task: Option<tokio::task::JoinHandle<DrainedStream>>,
    mut stderr_task: Option<tokio::task::JoinHandle<DrainedStream>>,
    drain_stop: CancellationToken,
    child_pid: Option<u32>,
    grace: Duration,
    cancel: &CancellationToken,
) -> Result<String, OopsError> {
    let mut stdout_res: Option<DrainedStream> = None;
    let mut stderr_res: Option<DrainedStream> = None;
    let deadline = tokio::time::sleep(grace);
    tokio::pin!(deadline);

    while stdout_task.is_some() || stderr_task.is_some() {
        tokio::select! {
            // 排空期间优先响应外部取消。
            biased;
            _ = cancel.cancelled() => {
                if let Some(pid) = child_pid {
                    kill_process_group_by_pid(pid).await;
                }
                abort_if_some(&mut stdout_task);
                abort_if_some(&mut stderr_task);
                return Err(OopsError::Cancelled);
            }
            stream = await_join_opt(&mut stdout_task), if stdout_task.is_some() => {
                stdout_task = None;
                stdout_res = Some(stream);
            }
            stream = await_join_opt(&mut stderr_task), if stderr_task.is_some() => {
                stderr_task = None;
                stderr_res = Some(stream);
            }
            _ = &mut deadline => {
                // 宽限期满仍未 EOF（例如后台子进程继承管道）：清理进程组并终止排空任务。
                if let Some(pid) = child_pid {
                    kill_process_group_by_pid(pid).await;
                }
                drain_stop.cancel();
                if let Some(stream) = finish_or_abort(&mut stdout_task).await {
                    stdout_res = Some(stream);
                }
                if let Some(stream) = finish_or_abort(&mut stderr_task).await {
                    stderr_res = Some(stream);
                }
                break;
            }
        }
    }

    let stdout = stdout_res.unwrap_or_else(DrainedStream::empty);
    let stderr = stderr_res.unwrap_or_else(DrainedStream::empty);
    Ok(combine_streams(stdout, stderr, MAX_OUTPUT_BYTES))
}

fn combine_streams(stdout: DrainedStream, stderr: DrainedStream, max_bytes: usize) -> String {
    let mut notes = Vec::new();
    if let Some(report) = stdout.spill {
        notes.push(report.format_note("stdout"));
    }
    if let Some(report) = stderr.spill {
        notes.push(report.format_note("stderr"));
    }
    let footer = if notes.is_empty() {
        String::new()
    } else {
        format!("\n{}", notes.join("\n"))
    };
    let body_budget = max_bytes.saturating_sub(footer.len());

    let stdout = stdout.buf;
    let stderr = stderr.buf;
    let body = match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.into_string_with_limit(body_budget),
        (true, false) => stderr.into_string_with_limit(body_budget),
        (false, false) => {
            if stdout.omitted_bytes == 0 && stderr.omitted_bytes == 0 {
                let mut out_bytes = stdout.head;
                out_bytes.extend(stdout.tail);
                let mut err_bytes = stderr.head;
                err_bytes.extend(stderr.tail);
                let out_str = String::from_utf8_lossy(&out_bytes);
                let err_str = String::from_utf8_lossy(&err_bytes);
                let combined = if out_str.ends_with('\n') {
                    format!("{out_str}{err_str}")
                } else {
                    format!("{out_str}\n{err_str}")
                };
                truncate_head_tail(&combined, body_budget)
            } else {
                // 若某一路未截断且不足一半预算，把剩余额度让给另一路。
                let half = body_budget / 2;
                let (out_budget, err_budget) =
                    if stdout.omitted_bytes == 0 && stdout.stored_bytes() < half {
                        let b = stdout.stored_bytes();
                        (b, body_budget.saturating_sub(b))
                    } else if stderr.omitted_bytes == 0 && stderr.stored_bytes() < half {
                        let b = stderr.stored_bytes();
                        (body_budget.saturating_sub(b), b)
                    } else {
                        (half, body_budget.saturating_sub(half))
                    };

                let out_str = stdout.into_string_with_limit(out_budget);
                let err_str = stderr.into_string_with_limit(err_budget);
                if out_str.ends_with('\n') {
                    format!("{out_str}{err_str}")
                } else {
                    format!("{out_str}\n{err_str}")
                }
            }
        }
    };

    if footer.is_empty() {
        body
    } else {
        format!("{body}{footer}")
    }
}

pub(super) async fn kill_process_group_by_pid(pid: u32) {
    #[cfg(unix)]
    {
        let pgid = format!("-{pid}");
        // 依次尝试多种参数与路径，兼容不同环境的 kill 实现。
        let attempts: &[(&str, &[&str])] = &[
            ("kill", &["-KILL", "--", &pgid]),
            ("kill", &["-9", &pgid]),
            ("/bin/kill", &["-9", &pgid]),
        ];
        for (bin, args) in attempts {
            let mut cmd = Command::new(bin);
            cmd.args(*args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            if let Ok(Ok(status)) = tokio::time::timeout(KILL_CMD_TIMEOUT, cmd.status()).await
                && status.success()
            {
                break;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

async fn kill_process_group(pid: Option<u32>, child: &mut tokio::process::Child) {
    if let Some(pid) = pid {
        kill_process_group_by_pid(pid).await;
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(KILL_CMD_TIMEOUT, child.wait()).await;
}

fn truncate_head_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let half = max_bytes / 2;
    let head_end = text.floor_char_boundary(half);
    let tail_start = text.ceil_char_boundary(text.len().saturating_sub(half));
    let omitted = tail_start.saturating_sub(head_end);
    format!(
        "{}\n[... omitted {omitted} bytes ...]\n{}",
        &text[..head_end],
        &text[tail_start..]
    )
}

#[cfg(test)]
#[path = "bash_tests.rs"]
mod tests;
