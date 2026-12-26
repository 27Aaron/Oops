use std::collections::VecDeque;
use std::ffi::OsString;
use std::process::Stdio;
use std::time::Duration;

use oops_proto::{ApprovalPreview, OopsError, ToolSpec};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::llm::BoxFuture;
use crate::tools::{
    Tool, ToolCapability, ToolContext, ToolInspection, ToolOutput, parse_args, truncate_generic,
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
}

impl BashTool {
    pub(crate) fn with_extra_scrub_vars(extra_scrub_vars: Vec<String>) -> Self {
        Self { extra_scrub_vars }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArgs {
    command: String,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

impl Tool for BashTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "Execute a stateless shell command inside the workspace with timeout and output limits."
                .into(),
            input_schema_json: r#"{"type":"object","properties":{"command":{"type":"string","description":"Shell command to execute via bash -c."},"workdir":{"type":"string","description":"Optional working directory inside the workspace."},"timeout_secs":{"type":"integer","minimum":1,"maximum":600,"description":"Timeout in seconds (default 120)."}},"required":["command"],"additionalProperties":false}"#
                .into(),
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
                ToolInspection::Preview(ApprovalPreview::Command {
                    command: args.command,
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

            let cwd = match args.workdir.as_deref() {
                Some(dir) => match ctx.workspace.resolve_existing(dir) {
                    Ok(p) if p.is_dir() => p,
                    Ok(_) => {
                        return Ok(ToolOutput::err(format!(
                            "workdir `{dir}` is not a directory"
                        )));
                    }
                    Err(err) => return Ok(ToolOutput::err(err.to_string())),
                },
                None => ctx.workspace.path().to_path_buf(),
            };

            let timeout = Duration::from_secs(
                args.timeout_secs
                    .unwrap_or(DEFAULT_TIMEOUT_SECS)
                    .clamp(1, MAX_TIMEOUT_SECS),
            );

            run_command(&args.command, &cwd, timeout, &self.extra_scrub_vars, ctx).await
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
    let mut stdout_task = child
        .stdout
        .take()
        .map(|r| spawn_drain(r, drain_stop.clone()));
    let mut stderr_task = child
        .stderr
        .take()
        .map(|r| spawn_drain(r, drain_stop.clone()));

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

fn scrub_sensitive_env(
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

fn trim_trailing_incomplete_utf8(bytes: &[u8]) -> &[u8] {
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

fn trim_leading_utf8_continuations(bytes: &[u8]) -> &[u8] {
    let mut skip = 0usize;
    while skip < bytes.len().min(3) && (bytes[skip] & 0xC0) == 0x80 {
        skip += 1;
    }
    &bytes[skip..]
}

fn spawn_drain<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    stop: CancellationToken,
) -> tokio::task::JoinHandle<BoundedHeadTail> {
    tokio::spawn(async move {
        let mut buf = BoundedHeadTail::new(MAX_OUTPUT_BYTES);
        let mut chunk = [0u8; DRAIN_CHUNK_BYTES];
        loop {
            tokio::select! {
                // 管道持续输出时优先响应停止信号。
                biased;
                _ = stop.cancelled() => break,
                res = reader.read(&mut chunk) => match res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.push(&chunk[..n]),
                },
            }
        }
        buf
    })
}

async fn await_join_opt(
    slot: &mut Option<tokio::task::JoinHandle<BoundedHeadTail>>,
) -> BoundedHeadTail {
    match slot.as_mut() {
        Some(handle) => handle
            .await
            .unwrap_or_else(|_| BoundedHeadTail::new(MAX_OUTPUT_BYTES)),
        None => std::future::pending().await,
    }
}

fn abort_if_some(slot: &mut Option<tokio::task::JoinHandle<BoundedHeadTail>>) {
    if let Some(handle) = slot.take() {
        handle.abort();
    }
}

async fn finish_or_abort(
    slot: &mut Option<tokio::task::JoinHandle<BoundedHeadTail>>,
) -> Option<BoundedHeadTail> {
    let mut handle = slot.take()?;
    match tokio::time::timeout(DRAIN_ABORT_GRACE, &mut handle).await {
        Ok(Ok(buf)) => Some(buf),
        _ => {
            handle.abort();
            None
        }
    }
}

async fn collect_output_bounded(
    mut stdout_task: Option<tokio::task::JoinHandle<BoundedHeadTail>>,
    mut stderr_task: Option<tokio::task::JoinHandle<BoundedHeadTail>>,
    drain_stop: CancellationToken,
    child_pid: Option<u32>,
    grace: Duration,
    cancel: &CancellationToken,
) -> Result<String, OopsError> {
    let mut stdout_res: Option<BoundedHeadTail> = None;
    let mut stderr_res: Option<BoundedHeadTail> = None;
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
            buf = await_join_opt(&mut stdout_task), if stdout_task.is_some() => {
                stdout_task = None;
                stdout_res = Some(buf);
            }
            buf = await_join_opt(&mut stderr_task), if stderr_task.is_some() => {
                stderr_task = None;
                stderr_res = Some(buf);
            }
            _ = &mut deadline => {
                // 宽限期满仍未 EOF（例如后台子进程继承管道）：清理进程组并终止排空任务。
                if let Some(pid) = child_pid {
                    kill_process_group_by_pid(pid).await;
                }
                drain_stop.cancel();
                if let Some(buf) = finish_or_abort(&mut stdout_task).await {
                    stdout_res = Some(buf);
                }
                if let Some(buf) = finish_or_abort(&mut stderr_task).await {
                    stderr_res = Some(buf);
                }
                break;
            }
        }
    }

    let stdout = stdout_res.unwrap_or_else(|| BoundedHeadTail::new(MAX_OUTPUT_BYTES));
    let stderr = stderr_res.unwrap_or_else(|| BoundedHeadTail::new(MAX_OUTPUT_BYTES));
    Ok(combine_streams(stdout, stderr, MAX_OUTPUT_BYTES))
}

fn combine_streams(stdout: BoundedHeadTail, stderr: BoundedHeadTail, max_bytes: usize) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.into_string_with_limit(max_bytes),
        (true, false) => stderr.into_string_with_limit(max_bytes),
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
                return truncate_head_tail(&combined, max_bytes);
            }

            // 若某一路未截断且不足一半预算，把剩余额度让给另一路。
            let half = max_bytes / 2;
            let (out_budget, err_budget) =
                if stdout.omitted_bytes == 0 && stdout.stored_bytes() < half {
                    let b = stdout.stored_bytes();
                    (b, max_bytes.saturating_sub(b))
                } else if stderr.omitted_bytes == 0 && stderr.stored_bytes() < half {
                    let b = stderr.stored_bytes();
                    (max_bytes.saturating_sub(b), b)
                } else {
                    (half, max_bytes.saturating_sub(half))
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
}

async fn kill_process_group_by_pid(pid: u32) {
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
    let head_end = floor_char_boundary(text, half);
    let tail_start = ceil_char_boundary(text, text.len().saturating_sub(half));
    let omitted = tail_start.saturating_sub(head_end);
    format!(
        "{}\n[... omitted {omitted} bytes ...]\n{}",
        &text[..head_end],
        &text[tail_start..]
    )
}

fn floor_char_boundary(s: &str, max: usize) -> usize {
    let mut idx = max.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, min: usize) -> usize {
    let mut idx = min.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_support::TestDir;

    fn make_ctx(tag: &str) -> (TestDir, ToolContext) {
        let dir = TestDir::new(tag);
        let ctx = dir.tool_context();
        (dir, ctx)
    }

    #[tokio::test]
    async fn captures_stdout_stderr_and_exit_code() {
        let (_dir, ctx) = make_ctx("io");

        let ok = BashTool::default()
            .execute(r#"{"command":"echo out && echo err >&2"}"#, &ctx)
            .await
            .unwrap();
        assert!(!ok.is_error);
        assert!(ok.content.contains("out"));
        assert!(ok.content.contains("err"));

        let fail = BashTool::default()
            .execute(r#"{"command":"echo bad >&2; exit 7"}"#, &ctx)
            .await
            .unwrap();
        assert!(fail.is_error);
        assert!(fail.content.contains("exit code 7"));
        assert!(fail.content.contains("bad"));
    }

    #[tokio::test]
    async fn truncates_large_utf8_output_head_and_tail() {
        let text = "中".repeat(20_000);
        let truncated = truncate_head_tail(&text, MAX_OUTPUT_BYTES);
        assert!(truncated.contains("omitted"));
        assert!(truncated.starts_with('中'));
        assert!(truncated.ends_with('中'));
    }

    #[tokio::test]
    async fn timeout_kills_process_group_including_grandchild() {
        let (dir, ctx) = make_ctx("timeout");
        let pid_file = dir.join("child.pid");
        let cmd = format!("sleep 30 & echo $! > {} && wait", pid_file.display());
        let input = serde_json::json!({ "command": cmd, "timeout_secs": 1 }).to_string();

        let out = BashTool::default().execute(&input, &ctx).await.unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("timed out"));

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
            assert!(!alive, "grandchild process {pid} should be killed");
        }
    }

    #[tokio::test]
    async fn cancels_running_command() {
        let (_dir, ctx) = make_ctx("cancel");
        let trigger = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            trigger.cancel();
        });

        let err = BashTool::default()
            .execute(r#"{"command":"sleep 30"}"#, &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Cancelled));
    }

    #[test]
    fn identifies_sensitive_env_keys() {
        for key in [
            "OOPS_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "DB_PASSWORD",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "SSH_PRIVATE_KEY",
            "api_key",
        ] {
            assert!(is_sensitive_env_key(key), "expected sensitive: {key}");
        }
        for key in [
            "PATH",
            "HOME",
            "USER",
            "CARGO_HOME",
            "RUSTFLAGS",
            "TERM",
            "XDG_CONFIG_HOME",
        ] {
            assert!(!is_sensitive_env_key(key), "expected safe: {key}");
        }
    }

    #[tokio::test]
    async fn scrub_sensitive_env_removes_credentials_and_custom_api_key_env_from_child() {
        let mut cmd = Command::new("bash");
        cmd.arg("-c").arg(
            r#"printf "%s|%s|%s|%s|%s|%s|%s" "$OOPS_API_KEY" "$AWS_SECRET_ACCESS_KEY" "$GITHUB_TOKEN" "$DB_PASSWORD" "$MY_CREDENTIALS" "$MAGPIE_KEY" "$OOPS_SAFE_VAR""#,
        );
        cmd.env("OOPS_API_KEY", "sk-secret")
            .env("AWS_SECRET_ACCESS_KEY", "aws-secret")
            .env("GITHUB_TOKEN", "ghp-secret")
            .env("DB_PASSWORD", "pw-secret")
            .env("MY_CREDENTIALS", "cred-secret")
            .env("MAGPIE_KEY", "custom-profile-secret")
            .env("OOPS_SAFE_VAR", "visible");

        let extra = vec!["magpie_key".to_owned()];
        scrub_sensitive_env(
            &mut cmd,
            [
                "OOPS_API_KEY",
                "AWS_SECRET_ACCESS_KEY",
                "GITHUB_TOKEN",
                "DB_PASSWORD",
                "MY_CREDENTIALS",
                "MAGPIE_KEY",
                "OOPS_SAFE_VAR",
            ]
            .into_iter()
            .map(OsString::from),
            &extra,
        );

        let output = cmd.output().await.unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "||||||visible");
    }

    #[tokio::test]
    async fn bash_tool_does_not_leak_parent_sensitive_env() {
        let (_dir, ctx) = make_ctx("env-scrub");
        let out = BashTool::default()
            .execute(r#"{"command":"env | cut -d= -f1"}"#, &ctx)
            .await
            .unwrap();
        assert!(!out.is_error);
        for key in out.content.lines() {
            assert!(
                !is_sensitive_env_key(key),
                "sensitive env leaked into bash child: {key}"
            );
        }
    }

    #[test]
    fn bounded_head_tail_caps_memory_and_preserves_utf8() {
        let mut buf = BoundedHeadTail::new(MAX_OUTPUT_BYTES);
        let chunk = "中".repeat(4096);
        for _ in 0..100 {
            buf.push(chunk.as_bytes());
            assert!(buf.stored_bytes() <= MAX_OUTPUT_BYTES);
        }
        assert!(buf.omitted_bytes > 0);
        let rendered = buf.into_string_with_limit(MAX_OUTPUT_BYTES);
        assert!(rendered.contains("omitted"));
        assert!(rendered.starts_with('中'));
        assert!(rendered.ends_with('中'));
        assert!(!rendered.contains('\u{FFFD}'));
        assert!(rendered.len() <= MAX_OUTPUT_BYTES + 128);
    }

    #[tokio::test]
    async fn streams_large_command_output_without_unbounded_buffering() {
        let (_dir, ctx) = make_ctx("stream-bound");
        let out = BashTool::default()
            .execute(
                r#"{"command":"head -c 524288 /dev/zero | tr '\\0' 'a'"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert!(out.content.contains("omitted"));
        assert!(out.content.len() <= MAX_OUTPUT_BYTES + 128);
    }

    #[tokio::test]
    async fn background_child_inheriting_pipes_does_not_hang() {
        let (dir, ctx) = make_ctx("bg-pipe");
        let pid_file = dir.join("bg.pid");
        let cmd = format!("echo ready; sleep 30 & echo $! > {}", pid_file.display());
        let input = serde_json::json!({ "command": cmd, "timeout_secs": 10 }).to_string();

        let started = tokio::time::Instant::now();
        let out = BashTool::default().execute(&input, &ctx).await.unwrap();
        let elapsed = started.elapsed();

        assert!(!out.is_error, "unexpected error: {}", out.content);
        assert!(out.content.contains("ready"));
        assert!(
            elapsed < Duration::from_secs(3),
            "background pipe holder hung for {elapsed:?}"
        );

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
            assert!(!alive, "background child {pid} should be cleaned up");
        }
    }

    #[tokio::test]
    async fn cancel_during_exit_drain_grace_returns_cancelled() {
        let (_dir, ctx) = make_ctx("cancel-drain");
        let trigger = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            trigger.cancel();
        });

        let started = tokio::time::Instant::now();
        let err = BashTool::default()
            .execute(r#"{"command":"sleep 30 &","timeout_secs":10}"#, &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
