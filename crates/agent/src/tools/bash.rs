use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use oops_proto::ToolKind;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::bg_tasks::BgTaskOp;
use crate::tools::{PendingAction, PreparedCall, PreparedCommand, ToolOutcome};

const MAX_BASH_TIMEOUT_MS: u64 = 300_000;
const MAX_BASH_TIMEOUT: Duration = Duration::from_millis(MAX_BASH_TIMEOUT_MS);
const SUMMARY_PREVIEW_LIMIT: usize = 80;
const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(100);
const SCRUBBED_ENV_VARS: &[&str] = &["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "OOPS_API_KEY"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BashInput {
    command: Option<String>,
    timeout_ms: Option<u64>,
    #[serde(default)]
    run_in_background: bool,
    #[serde(default)]
    unsandboxed: bool,
    task_action: Option<String>,
    task_id: Option<String>,
}

pub(crate) fn prepare(
    arguments_json: &str,
    default_timeout: Duration,
    max_output_bytes: usize,
    sandbox: oops_proto::SandboxConfig,
    writable_dirs: Vec<PathBuf>,
) -> PreparedCall {
    let input = match serde_json::from_str::<BashInput>(arguments_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            return PreparedCall::Immediate {
                tool: ToolKind::Bash,
                summary: "bash (invalid arguments)".to_string(),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("invalid arguments for `bash`: {err}"),
                },
            };
        }
    };

    if let Some(raw_action) = input.task_action.as_deref() {
        let action = raw_action.trim().to_ascii_lowercase();
        let op = match action.as_str() {
            "list" => Ok(BgTaskOp::List),
            "status" => input
                .task_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|id| BgTaskOp::Status(id.to_string()))
                .ok_or("`task_id` is required for `task_action = \"status\"`"),
            "output" => input
                .task_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|id| BgTaskOp::Output(id.to_string()))
                .ok_or("`task_id` is required for `task_action = \"output\"`"),
            "kill" => input
                .task_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|id| BgTaskOp::Kill(id.to_string()))
                .ok_or("`task_id` is required for `task_action = \"kill\"`"),
            _ => Err("`task_action` must be one of `list`, `status`, `output`, or `kill`"),
        };
        return match op {
            Ok(op) => {
                let target = match &op {
                    BgTaskOp::List => "task:list".to_string(),
                    BgTaskOp::Status(id) => format!("task:status {id}"),
                    BgTaskOp::Output(id) => format!("task:output {id}"),
                    BgTaskOp::Kill(id) => format!("task:kill {id}"),
                };
                let summary = format!("bash {target}");
                PreparedCall::Action(PendingAction::BackgroundTaskOp {
                    op,
                    summary,
                    target,
                })
            }
            Err(msg) => PreparedCall::Immediate {
                tool: ToolKind::Bash,
                summary: "bash (invalid task_action)".to_string(),
                outcome: ToolOutcome {
                    ok: false,
                    output: msg.to_string(),
                },
            },
        };
    }

    let command = input.command.unwrap_or_default();
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return PreparedCall::Immediate {
            tool: ToolKind::Bash,
            summary: "bash (empty command)".to_string(),
            outcome: ToolOutcome {
                ok: false,
                output: "`command` must not be empty".to_string(),
            },
        };
    }

    let timeout = match input.timeout_ms {
        Some(0) => {
            return PreparedCall::Immediate {
                tool: ToolKind::Bash,
                summary: format!("bash: {}", preview_command(trimmed)),
                outcome: ToolOutcome {
                    ok: false,
                    output: "`timeout_ms` must be greater than zero".to_string(),
                },
            };
        }
        Some(ms) => Duration::from_millis(ms.min(MAX_BASH_TIMEOUT_MS)),
        None => default_timeout.min(MAX_BASH_TIMEOUT),
    };

    let prefix = match (
        input.run_in_background,
        input.unsandboxed && sandbox.enabled,
    ) {
        (true, true) => "bash [bg][UNSANDBOXED]: ",
        (true, false) => "bash [bg]: ",
        (false, true) => "bash [UNSANDBOXED]: ",
        (false, false) => "bash: ",
    };

    PreparedCall::Action(PendingAction::Command(PreparedCommand {
        summary: format!("{prefix}{}", preview_command(trimmed)),
        command,
        timeout,
        max_output_bytes,
        run_in_background: input.run_in_background,
        unsandboxed: input.unsandboxed,
        sandbox,
        writable_dirs,
    }))
}

pub(crate) fn prepare_local_shell(
    command: &str,
    default_timeout: Duration,
    max_output_bytes: usize,
) -> PreparedCommand {
    PreparedCommand {
        summary: format!("! {}", preview_command(command.trim())),
        command: command.to_string(),
        timeout: default_timeout.min(MAX_BASH_TIMEOUT),
        max_output_bytes,
        run_in_background: false,
        unsandboxed: true,
        sandbox: oops_proto::SandboxConfig::default(),
        writable_dirs: Vec::new(),
    }
}

pub(crate) async fn execute(
    workspace_root: PathBuf,
    prepared: PreparedCommand,
    output_tx: mpsc::Sender<String>,
    cancel: CancellationToken,
) -> ToolOutcome {
    let started = tokio::time::Instant::now();
    let mut cmd = match crate::sandbox::build_bash_with_sandbox(
        &workspace_root,
        &prepared.writable_dirs,
        &prepared.sandbox,
        prepared.unsandboxed,
        &prepared.command,
    ) {
        Ok(cmd) => cmd,
        Err(reason) => {
            return ToolOutcome {
                ok: false,
                output: reason,
            };
        }
    };

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return ToolOutcome {
                ok: false,
                output: format!("failed to spawn `bash`: {err}"),
            };
        }
    };

    let child_pid = child.id();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let pipe_cancel = CancellationToken::new();
    let deadline = safe_deadline(prepared.timeout);

    let max_bytes = prepared.max_output_bytes;
    let stdout_cancel = pipe_cancel.clone();
    let stdout_tx = output_tx.clone();
    let stdout_task = tokio::spawn(async move {
        match stdout_pipe {
            Some(pipe) => read_bounded(pipe, max_bytes, stdout_tx, stdout_cancel).await,
            None => CapturedStream::default(),
        }
    });
    let stderr_cancel = pipe_cancel.clone();
    let stderr_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(pipe) => read_bounded(pipe, max_bytes, output_tx, stderr_cancel).await,
            None => CapturedStream::default(),
        }
    });

    enum WaitOutcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        TimedOut,
        Cancelled,
    }

    let wait_outcome = tokio::select! {
        () = cancel.cancelled() => WaitOutcome::Cancelled,
        () = tokio::time::sleep_until(deadline) => WaitOutcome::TimedOut,
        status = child.wait() => WaitOutcome::Exited(status),
    };

    match wait_outcome {
        WaitOutcome::Exited(Ok(status)) => {
            match drain_pipes(stdout_task, stderr_task, &pipe_cancel, deadline, &cancel).await {
                PipeDrainOutcome::Completed(stdout, stderr) => {
                    let code = status.code().unwrap_or(-1);
                    let elapsed_ms = started.elapsed().as_millis();
                    let output = format_command_output(
                        format!("exit_code: {code}\nduration_ms: {elapsed_ms}"),
                        &stdout,
                        &stderr,
                    );
                    ToolOutcome {
                        ok: status.success(),
                        output,
                    }
                }
                PipeDrainOutcome::TimedOut(stdout, stderr) => {
                    platform::kill_process_tree(child_pid);
                    let output = format_command_output(
                        format!("command timed out after {}ms", prepared.timeout.as_millis()),
                        &stdout,
                        &stderr,
                    );
                    ToolOutcome { ok: false, output }
                }
                PipeDrainOutcome::Cancelled => {
                    platform::kill_process_tree(child_pid);
                    ToolOutcome {
                        ok: false,
                        output: "command cancelled".to_string(),
                    }
                }
            }
        }
        WaitOutcome::Exited(Err(err)) => {
            terminate_and_reap(&mut child, child_pid).await;
            pipe_cancel.cancel();
            let _ = tokio::join!(stdout_task, stderr_task);
            ToolOutcome {
                ok: false,
                output: format!("failed waiting for `bash` process: {err}"),
            }
        }
        WaitOutcome::TimedOut => {
            terminate_and_reap(&mut child, child_pid).await;
            let grace_deadline = safe_deadline(PIPE_DRAIN_GRACE);
            match drain_pipes(
                stdout_task,
                stderr_task,
                &pipe_cancel,
                grace_deadline,
                &cancel,
            )
            .await
            {
                PipeDrainOutcome::Completed(stdout, stderr)
                | PipeDrainOutcome::TimedOut(stdout, stderr) => {
                    let output = format_command_output(
                        format!("command timed out after {}ms", prepared.timeout.as_millis()),
                        &stdout,
                        &stderr,
                    );
                    ToolOutcome { ok: false, output }
                }
                PipeDrainOutcome::Cancelled => ToolOutcome {
                    ok: false,
                    output: "command cancelled".to_string(),
                },
            }
        }
        WaitOutcome::Cancelled => {
            terminate_and_reap(&mut child, child_pid).await;
            pipe_cancel.cancel();
            let _ = tokio::join!(stdout_task, stderr_task);
            ToolOutcome {
                ok: false,
                output: "command cancelled".to_string(),
            }
        }
    }
}

enum PipeDrainOutcome {
    Completed(CapturedStream, CapturedStream),
    TimedOut(CapturedStream, CapturedStream),
    Cancelled,
}

async fn drain_pipes(
    mut stdout_task: tokio::task::JoinHandle<CapturedStream>,
    mut stderr_task: tokio::task::JoinHandle<CapturedStream>,
    pipe_cancel: &CancellationToken,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> PipeDrainOutcome {
    let mut stdout_done: Option<CapturedStream> = None;
    let mut stderr_done: Option<CapturedStream> = None;
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);

    while stdout_done.is_none() || stderr_done.is_none() {
        tokio::select! {
            () = cancel.cancelled() => {
                pipe_cancel.cancel();
                if stdout_done.is_none() {
                    let _ = stdout_task.await;
                }
                if stderr_done.is_none() {
                    let _ = stderr_task.await;
                }
                return PipeDrainOutcome::Cancelled;
            }
            () = &mut sleep => {
                pipe_cancel.cancel();
                let out = match stdout_done {
                    Some(s) => s,
                    None => stdout_task.await.unwrap_or_default(),
                };
                let err = match stderr_done {
                    Some(s) => s,
                    None => stderr_task.await.unwrap_or_default(),
                };
                return PipeDrainOutcome::TimedOut(out, err);
            }
            res = &mut stdout_task, if stdout_done.is_none() => {
                stdout_done = Some(res.unwrap_or_default());
            }
            res = &mut stderr_task, if stderr_done.is_none() => {
                stderr_done = Some(res.unwrap_or_default());
            }
        }
    }

    PipeDrainOutcome::Completed(
        stdout_done.unwrap_or_default(),
        stderr_done.unwrap_or_default(),
    )
}

async fn terminate_and_reap(child: &mut Child, pid: Option<u32>) {
    platform::kill_process_tree(pid);
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[derive(Default)]
struct CapturedStream {
    bytes: Vec<u8>,
    omitted_bytes: usize,
}

async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
    output_tx: mpsc::Sender<String>,
    cancel: CancellationToken,
) -> CapturedStream {
    let mut captured = CapturedStream::default();
    let mut chunk = [0u8; 4096];
    let mut utf8_carry = Vec::new();

    loop {
        let read_res = tokio::select! {
            () = cancel.cancelled() => break,
            res = reader.read(&mut chunk) => res,
        };
        match read_res {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let raw = &chunk[..n];
                let remaining = limit.saturating_sub(captured.bytes.len());
                let take = n.min(remaining);
                if take > 0 {
                    captured.bytes.extend_from_slice(&raw[..take]);
                }
                captured.omitted_bytes = captured.omitted_bytes.saturating_add(n - take);
                if let Some(delta) = decode_streaming_utf8(&mut utf8_carry, raw) {
                    let _ = output_tx.try_send(delta);
                }
            }
        }
    }

    if !utf8_carry.is_empty() {
        let trailing = String::from_utf8_lossy(&utf8_carry).into_owned();
        if !trailing.is_empty() {
            let _ = output_tx.try_send(trailing);
        }
    }

    captured
}

fn decode_streaming_utf8(carry: &mut Vec<u8>, bytes: &[u8]) -> Option<String> {
    carry.extend_from_slice(bytes);
    let mut out = String::new();

    loop {
        match std::str::from_utf8(carry) {
            Ok(valid) => {
                out.push_str(valid);
                carry.clear();
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0
                    && let Ok(prefix) = std::str::from_utf8(&carry[..valid_up_to])
                {
                    out.push_str(prefix);
                }
                match err.error_len() {
                    Some(invalid_len) => {
                        out.push('\u{FFFD}');
                        carry.drain(..valid_up_to + invalid_len);
                    }
                    None => {
                        if valid_up_to > 0 {
                            carry.drain(..valid_up_to);
                        }
                        break;
                    }
                }
            }
        }
    }

    (!out.is_empty()).then_some(out)
}

fn format_command_output(
    header: String,
    stdout: &CapturedStream,
    stderr: &CapturedStream,
) -> String {
    let mut out = header;

    if !stdout.bytes.is_empty() || stdout.omitted_bytes > 0 {
        out.push_str("\n--- stdout ---\n");
        out.push_str(&String::from_utf8_lossy(&stdout.bytes));
        if !out.ends_with('\n') {
            out.push('\n');
        }
        if stdout.omitted_bytes > 0 {
            out.push_str(&format!(
                "[truncated: omitted {} bytes of stdout]\n",
                stdout.omitted_bytes
            ));
        }
    }

    if !stderr.bytes.is_empty() || stderr.omitted_bytes > 0 {
        out.push_str("\n--- stderr ---\n");
        out.push_str(&String::from_utf8_lossy(&stderr.bytes));
        if !out.ends_with('\n') {
            out.push('\n');
        }
        if stderr.omitted_bytes > 0 {
            out.push_str(&format!(
                "[truncated: omitted {} bytes of stderr]\n",
                stderr.omitted_bytes
            ));
        }
    }

    out
}

fn preview_command(command: &str) -> String {
    let single_line: String = command
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ; ");
    if single_line.chars().count() <= SUMMARY_PREVIEW_LIMIT {
        return single_line;
    }
    let truncated: String = single_line
        .chars()
        .take(SUMMARY_PREVIEW_LIMIT.saturating_sub(3))
        .collect();
    format!("{truncated}...")
}

#[cfg(unix)]
mod platform {
    use rustix::process::{Pid, Signal, kill_process_group};
    use tokio::process::Command;

    pub(super) fn configure_command(cmd: &mut Command) {
        // Own process group (pgid == child pid) so kill_process_group terminates descendants too.
        cmd.process_group(0);
    }

    pub(super) fn kill_process_tree(pid: Option<u32>) {
        if let Some(raw) = pid
            && let Ok(signed) = i32::try_from(raw)
            && let Some(pgid) = Pid::from_raw(signed)
        {
            let _ = kill_process_group(pgid, Signal::KILL);
        }
    }
}

#[cfg(not(unix))]
mod platform {
    use tokio::process::Command;

    pub(super) fn configure_command(_cmd: &mut Command) {}

    pub(super) fn kill_process_tree(_pid: Option<u32>) {}
}

pub(crate) fn kill_process_tree(pid: Option<u32>) {
    platform::kill_process_tree(pid);
}

pub(crate) fn configure_process_group(cmd: &mut Command) {
    platform::configure_command(cmd);
}

pub(crate) fn scrub_provider_env_vars(cmd: &mut Command) {
    scrub_provider_env(cmd);
}

pub(crate) fn build_bash_command(workspace_root: &Path, command: &str) -> Command {
    build_command(workspace_root, command)
}

fn build_command(workspace_root: &Path, command: &str) -> Command {
    let mut cmd = Command::new("bash");
    cmd.args(["-c", command])
        .current_dir(workspace_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    scrub_provider_env(&mut cmd);
    platform::configure_command(&mut cmd);
    cmd
}

fn scrub_provider_env(cmd: &mut Command) {
    for key in SCRUBBED_ENV_VARS {
        cmd.env_remove(key);
    }
}

fn safe_deadline(duration: Duration) -> tokio::time::Instant {
    let now = tokio::time::Instant::now();
    let bounded = duration.min(MAX_BASH_TIMEOUT);
    now.checked_add(bounded).unwrap_or(now)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn build_command_scrubs_provider_api_key_env_vars() {
        let ws = TempDir::new().expect("ws");
        let cmd = build_command(ws.path(), "true");
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        for key in SCRUBBED_ENV_VARS {
            assert!(
                envs.contains(&(OsStr::new(key), None)),
                "expected `{key}` to be explicitly removed from bash command env"
            );
        }

        let mut probe = Command::new("bash");
        probe
            .args([
                "-c",
                "printf '%s|%s|%s|%s' \"${OPENAI_API_KEY:-unset}\" \"${ANTHROPIC_API_KEY:-unset}\" \"${OOPS_API_KEY:-unset}\" \"${OOPS_KEEP_VAR:-unset}\"",
            ])
            .current_dir(ws.path())
            .env("OPENAI_API_KEY", "dummy-openai-value")
            .env("ANTHROPIC_API_KEY", "dummy-anthropic-value")
            .env("OOPS_API_KEY", "dummy-oops-value")
            .env("OOPS_KEEP_VAR", "kept");
        scrub_provider_env(&mut probe);

        let output = probe.output().await.expect("spawn probe bash");
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "unset|unset|unset|kept"
        );
    }

    #[test]
    fn prepare_clamps_extreme_default_timeout_and_safe_deadline_does_not_panic() {
        let prepared = prepare(
            r#"{"command":"echo ok"}"#,
            Duration::from_secs(u64::MAX),
            1024,
            oops_proto::SandboxConfig::default(),
            Vec::new(),
        );
        match prepared {
            PreparedCall::Action(PendingAction::Command(cmd)) => {
                assert_eq!(cmd.timeout, MAX_BASH_TIMEOUT)
            }
            _ => panic!("expected PreparedCall::Action(PendingAction::Command)"),
        }

        let now = tokio::time::Instant::now();
        let deadline = safe_deadline(Duration::MAX);
        assert!(deadline >= now);
    }

    #[test]
    fn prepare_preserves_full_multiline_command_while_truncating_summary() {
        let full_command = "set -euo pipefail\nprintf 'prefix-padding-0123456789-abcdefghijklmnopqrstuvwxyz-0123456789\\n'\n\techo 'TAIL_PAST_77_CHARS'";
        let args = serde_json::json!({ "command": full_command }).to_string();
        let prepared = prepare(
            &args,
            Duration::from_secs(30),
            4096,
            oops_proto::SandboxConfig::default(),
            Vec::new(),
        );
        match prepared {
            PreparedCall::Action(PendingAction::Command(cmd)) => {
                assert_eq!(cmd.command, full_command);
                assert!(cmd.summary.starts_with("bash: "));
                assert!(cmd.summary.ends_with("..."));
                assert!(!cmd.summary.contains("TAIL_PAST_77_CHARS"));
            }
            _ => panic!("expected PreparedCall::Action(PendingAction::Command)"),
        }
    }

    #[tokio::test]
    async fn execute_reports_exit_code_duration_and_streams() {
        let ws = TempDir::new().expect("ws");
        let prepared = PreparedCommand {
            summary: "bash: echo ok".to_string(),
            command: "printf 'out\\n'; printf 'err\\n' >&2".to_string(),
            timeout: Duration::from_secs(5),
            max_output_bytes: 1024,
            run_in_background: false,
            unsandboxed: false,
            sandbox: oops_proto::SandboxConfig::default(),
            writable_dirs: Vec::new(),
        };
        let (tx, _rx) = mpsc::channel(8);
        let outcome = execute(
            ws.path().to_path_buf(),
            prepared,
            tx,
            CancellationToken::new(),
        )
        .await;
        assert!(outcome.ok);
        assert!(outcome.output.contains("exit_code: 0\nduration_ms: "));
        assert!(outcome.output.contains("--- stdout ---\nout\n"));
        assert!(outcome.output.contains("--- stderr ---\nerr\n"));
    }
}
