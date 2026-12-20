use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use oops_proto::ToolKind;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

use crate::tools::{PreparedCommand, PreparedTool, ToolOutcome};

const MAX_BASH_TIMEOUT_MS: u64 = 300_000;
const SUMMARY_PREVIEW_LIMIT: usize = 80;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BashInput {
    command: String,
    timeout_ms: Option<u64>,
}

pub(crate) fn prepare(
    arguments_json: &str,
    default_timeout: Duration,
    max_output_bytes: usize,
) -> PreparedTool {
    let input = match serde_json::from_str::<BashInput>(arguments_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Bash,
                summary: "bash (invalid arguments)".to_string(),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("invalid arguments for `bash`: {err}"),
                },
            };
        }
    };

    let trimmed = input.command.trim();
    if trimmed.is_empty() {
        return PreparedTool::Immediate {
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
            return PreparedTool::Immediate {
                tool: ToolKind::Bash,
                summary: format!("bash: {}", preview_command(trimmed)),
                outcome: ToolOutcome {
                    ok: false,
                    output: "`timeout_ms` must be greater than zero".to_string(),
                },
            };
        }
        Some(ms) => Duration::from_millis(ms.min(MAX_BASH_TIMEOUT_MS)),
        None => default_timeout,
    };

    PreparedTool::Command(PreparedCommand {
        summary: format!("bash: {}", preview_command(trimmed)),
        command: input.command,
        timeout,
        max_output_bytes,
    })
}

pub(crate) async fn execute(
    workspace_root: PathBuf,
    prepared: PreparedCommand,
    cancel: CancellationToken,
) -> ToolOutcome {
    let mut cmd = Command::new("bash");
    cmd.args(["-c", &prepared.command])
        .current_dir(&workspace_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    platform::configure_command(&mut cmd);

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

    let max_bytes = prepared.max_output_bytes;
    let stdout_task = tokio::spawn(async move {
        match stdout_pipe {
            Some(pipe) => read_bounded(pipe, max_bytes).await,
            None => CapturedStream::default(),
        }
    });
    let stderr_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(pipe) => read_bounded(pipe, max_bytes).await,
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
        () = tokio::time::sleep(prepared.timeout) => WaitOutcome::TimedOut,
        status = child.wait() => WaitOutcome::Exited(status),
    };

    match wait_outcome {
        WaitOutcome::Exited(Ok(status)) => {
            let stdout = stdout_task.await.unwrap_or_default();
            let stderr = stderr_task.await.unwrap_or_default();
            let code = status.code().unwrap_or(-1);
            let output = format_command_output(format!("exit_code: {code}"), &stdout, &stderr);
            ToolOutcome {
                ok: status.success(),
                output,
            }
        }
        WaitOutcome::Exited(Err(err)) => {
            terminate_and_reap(&mut child, child_pid).await;
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            ToolOutcome {
                ok: false,
                output: format!("failed waiting for `bash` process: {err}"),
            }
        }
        WaitOutcome::TimedOut => {
            terminate_and_reap(&mut child, child_pid).await;
            let stdout = stdout_task.await.unwrap_or_default();
            let stderr = stderr_task.await.unwrap_or_default();
            let output = format_command_output(
                format!("command timed out after {}ms", prepared.timeout.as_millis()),
                &stdout,
                &stderr,
            );
            ToolOutcome { ok: false, output }
        }
        WaitOutcome::Cancelled => {
            terminate_and_reap(&mut child, child_pid).await;
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            ToolOutcome {
                ok: false,
                output: "command cancelled".to_string(),
            }
        }
    }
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

async fn read_bounded<R: AsyncRead + Unpin>(mut reader: R, limit: usize) -> CapturedStream {
    let mut captured = CapturedStream::default();
    let mut chunk = [0u8; 4096];

    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let remaining = limit.saturating_sub(captured.bytes.len());
                let take = n.min(remaining);
                captured.bytes.extend_from_slice(&chunk[..take]);
                captured.omitted_bytes = captured.omitted_bytes.saturating_add(n - take);
            }
        }
    }

    captured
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
        // Place the shell in its own process group so timeout/cancel terminates
        // both the shell and any descendant processes without leaving orphans.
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
