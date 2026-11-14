use std::ffi::OsString;
use std::process::Stdio;
use std::time::Duration;

use oops_proto::{OopsError, ToolSpec};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::llm::BoxFuture;
use crate::tools::{Tool, ToolContext, ToolOutput, parse_args};

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 600;
const MAX_OUTPUT_BYTES: usize = 32 * 1024;

pub struct BashTool;

#[derive(Deserialize)]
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

            run_command(&args.command, &cwd, timeout, ctx).await
        })
    }
}

async fn run_command(
    command: &str,
    cwd: &std::path::Path,
    timeout: Duration,
    ctx: &ToolContext,
) -> Result<ToolOutput, OopsError> {
    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // 清理父进程敏感凭据变量，防止通过子进程输出泄露到事件或会话日志。
    scrub_sensitive_env(&mut cmd, std::env::vars_os().map(|(k, _)| k));

    // 独立进程组，便于超时或取消时一次清理整个子进程树。
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => return Ok(ToolOutput::err(format!("failed to spawn bash: {err}"))),
    };
    let child_pid = child.id();

    let stdout_task = child.stdout.take().map(spawn_drain);
    let stderr_task = child.stderr.take().map(spawn_drain);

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
            Err(OopsError::Cancelled)
        }
        WaitOutcome::TimedOut => {
            kill_process_group(child_pid, &mut child).await;
            let combined = collect_output(stdout_task, stderr_task).await;
            let body = truncate_head_tail(&combined, MAX_OUTPUT_BYTES);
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
                    return Ok(ToolOutput::err(format!("failed waiting on command: {err}")));
                }
            };
            let combined = collect_output(stdout_task, stderr_task).await;
            let truncated = truncate_head_tail(&combined, MAX_OUTPUT_BYTES);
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

fn scrub_sensitive_env(cmd: &mut Command, keys: impl IntoIterator<Item = OsString>) {
    for key in keys {
        if key.to_str().is_some_and(is_sensitive_env_key) {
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

fn spawn_drain<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
) -> tokio::task::JoinHandle<Vec<u8>> {
    tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = reader.read_to_end(&mut buf).await;
        buf
    })
}

async fn collect_output(
    stdout_task: Option<tokio::task::JoinHandle<Vec<u8>>>,
    stderr_task: Option<tokio::task::JoinHandle<Vec<u8>>>,
) -> String {
    let stdout = match stdout_task {
        Some(h) => h.await.unwrap_or_default(),
        None => Vec::new(),
    };
    let stderr = match stderr_task {
        Some(h) => h.await.unwrap_or_default(),
        None => Vec::new(),
    };
    let out_str = String::from_utf8_lossy(&stdout);
    let err_str = String::from_utf8_lossy(&stderr);
    match (out_str.is_empty(), err_str.is_empty()) {
        (true, true) => String::new(),
        (false, true) => out_str.into_owned(),
        (true, false) => err_str.into_owned(),
        (false, false) => {
            if out_str.ends_with('\n') {
                format!("{out_str}{err_str}")
            } else {
                format!("{out_str}\n{err_str}")
            }
        }
    }
}

async fn kill_process_group(pid: Option<u32>, child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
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
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::workspace::WorkspaceRoot;

    fn make_ctx(tag: &str) -> (PathBuf, ToolContext) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("oops-bash-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let workspace = WorkspaceRoot::new(&dir).unwrap();
        (
            dir,
            ToolContext {
                workspace,
                cancel: CancellationToken::new(),
            },
        )
    }

    #[tokio::test]
    async fn captures_stdout_stderr_and_exit_code() {
        let (dir, ctx) = make_ctx("io");

        let ok = BashTool
            .execute(r#"{"command":"echo out && echo err >&2"}"#, &ctx)
            .await
            .unwrap();
        assert!(!ok.is_error);
        assert!(ok.content.contains("out"));
        assert!(ok.content.contains("err"));

        let fail = BashTool
            .execute(r#"{"command":"echo bad >&2; exit 7"}"#, &ctx)
            .await
            .unwrap();
        assert!(fail.is_error);
        assert!(fail.content.contains("exit code 7"));
        assert!(fail.content.contains("bad"));

        let _ = fs::remove_dir_all(&dir);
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

        let out = BashTool.execute(&input, &ctx).await.unwrap();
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

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancels_running_command() {
        let (dir, ctx) = make_ctx("cancel");
        let trigger = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            trigger.cancel();
        });

        let err = BashTool
            .execute(r#"{"command":"sleep 30"}"#, &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Cancelled));

        let _ = fs::remove_dir_all(&dir);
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
    async fn scrub_sensitive_env_removes_credentials_from_child() {
        let mut cmd = Command::new("bash");
        cmd.arg("-c").arg(
            r#"printf "%s|%s|%s|%s|%s|%s" "$OOPS_API_KEY" "$AWS_SECRET_ACCESS_KEY" "$GITHUB_TOKEN" "$DB_PASSWORD" "$MY_CREDENTIALS" "$OOPS_SAFE_VAR""#,
        );
        cmd.env("OOPS_API_KEY", "sk-secret")
            .env("AWS_SECRET_ACCESS_KEY", "aws-secret")
            .env("GITHUB_TOKEN", "ghp-secret")
            .env("DB_PASSWORD", "pw-secret")
            .env("MY_CREDENTIALS", "cred-secret")
            .env("OOPS_SAFE_VAR", "visible");

        scrub_sensitive_env(
            &mut cmd,
            [
                "OOPS_API_KEY",
                "AWS_SECRET_ACCESS_KEY",
                "GITHUB_TOKEN",
                "DB_PASSWORD",
                "MY_CREDENTIALS",
                "OOPS_SAFE_VAR",
            ]
            .into_iter()
            .map(OsString::from),
        );

        let output = cmd.output().await.unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "|||||visible");
    }

    #[tokio::test]
    async fn bash_tool_does_not_leak_parent_sensitive_env() {
        let (dir, ctx) = make_ctx("env-scrub");
        let out = BashTool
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
        let _ = fs::remove_dir_all(&dir);
    }
}
