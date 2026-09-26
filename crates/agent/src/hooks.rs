use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use oops_proto::{HookDefinition, HookEvent};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

/// Default per-hook timeout in seconds when `timeout_secs` is omitted.
pub const DEFAULT_HOOK_TIMEOUT_SECS: u64 = 15;
/// Hard ceiling on per-hook timeout in seconds.
pub const MAX_HOOK_TIMEOUT_SECS: u64 = 120;
/// Maximum UTF-8 bytes captured per hook stream (stdout or stderr).
pub const MAX_HOOK_OUTPUT_BYTES: usize = 32 * 1024;
const HOOK_PIPE_DRAIN_GRACE: Duration = Duration::from_millis(100);

/// Structured JSON payload written to a hook process's stdin.
#[derive(Debug, Clone, Serialize)]
pub struct HookPayload {
    pub event: &'static str,
    pub session_id: String,
    pub workspace_root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

/// Aggregated result of running all hooks matching an event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookRunOutcome {
    /// Non-`None` if a hook explicitly blocked the action (exit 2 or `decision = "block"`).
    pub blocked_reason: Option<String>,
    /// Additional context strings returned by hooks to inject for the model.
    pub additional_context: Vec<String>,
    /// User-visible warnings (timeouts, spawn failures, unexpected non-zero exit codes).
    pub warnings: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct HookStdoutJson {
    #[serde(default)]
    decision: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    additional_context: Option<String>,
}

/// Returns `true` if `matcher` matches `tool_name` (supports `*`, `?`, and `|` alternation).
#[must_use]
pub fn matcher_matches(matcher: Option<&str>, tool_name: Option<&str>) -> bool {
    let Some(raw_matcher) = matcher.map(str::trim).filter(|m| !m.is_empty()) else {
        return true;
    };
    if raw_matcher == "*" {
        return true;
    }
    let Some(tool) = tool_name.map(str::trim).filter(|t| !t.is_empty()) else {
        return false;
    };
    let tool_lower = tool.to_ascii_lowercase();
    raw_matcher
        .split('|')
        .map(str::trim)
        .filter(|pat| !pat.is_empty())
        .any(|pat| wildcard_match(&pat.to_ascii_lowercase(), &tool_lower))
}

/// Runs all hooks configured for `event` whose matcher accepts `payload.tool`, in order.
pub async fn run_hooks(
    hooks: &[HookDefinition],
    event: HookEvent,
    payload: &HookPayload,
    workspace_root: &Path,
    cancel: CancellationToken,
) -> HookRunOutcome {
    let mut outcome = HookRunOutcome::default();
    let matching: Vec<&HookDefinition> = hooks
        .iter()
        .filter(|h| {
            h.event == event && matcher_matches(h.matcher.as_deref(), payload.tool.as_deref())
        })
        .collect();
    if matching.is_empty() {
        return outcome;
    }

    let stdin_bytes = match serde_json::to_vec(payload) {
        Ok(bytes) => bytes,
        Err(err) => {
            outcome.warnings.push(format!(
                "failed to serialize {} hook payload: {err}",
                event.as_str()
            ));
            return outcome;
        }
    };

    for hook in matching {
        if cancel.is_cancelled() {
            break;
        }
        let single = run_single_hook(hook, event, &stdin_bytes, workspace_root, &cancel).await;
        outcome.additional_context.extend(single.additional_context);
        outcome.warnings.extend(single.warnings);
        if let Some(reason) = single.blocked_reason {
            outcome.blocked_reason = Some(reason);
            break;
        }
    }

    outcome
}

async fn run_single_hook(
    hook: &HookDefinition,
    event: HookEvent,
    stdin_bytes: &[u8],
    workspace_root: &Path,
    cancel: &CancellationToken,
) -> HookRunOutcome {
    let mut outcome = HookRunOutcome::default();
    let timeout_secs = hook
        .timeout_secs
        .unwrap_or(DEFAULT_HOOK_TIMEOUT_SECS)
        .clamp(1, MAX_HOOK_TIMEOUT_SECS);
    let timeout = Duration::from_secs(timeout_secs);

    let mut cmd = crate::tools::bash::build_bash_command(workspace_root, &hook.command);
    cmd.stdin(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            outcome.warnings.push(format!(
                "{} hook failed to spawn `{}`: {err}",
                event.as_str(),
                preview_cmd(&hook.command)
            ));
            return outcome;
        }
    };
    let pid = child.id();

    let pipe_cancel = CancellationToken::new();
    let stdin_cancel = pipe_cancel.child_token();
    let stdout_cancel = pipe_cancel.child_token();
    let stderr_cancel = pipe_cancel.child_token();

    let stdout_task = child.stdout.take().map(|s| {
        tokio::spawn(read_bounded_stream(
            s,
            MAX_HOOK_OUTPUT_BYTES,
            stdout_cancel.clone(),
        ))
    });
    let stderr_task = child.stderr.take().map(|s| {
        tokio::spawn(read_bounded_stream(
            s,
            MAX_HOOK_OUTPUT_BYTES,
            stderr_cancel.clone(),
        ))
    });
    let stdin_task = child.stdin.take().map(|mut stdin| {
        let payload = stdin_bytes.to_vec();
        let cancel = stdin_cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = cancel.cancelled() => {}
                () = async {
                    let _ = stdin.write_all(&payload).await;
                    let _ = stdin.shutdown().await;
                } => {}
            }
        })
    });

    let deadline = tokio::time::Instant::now() + timeout;
    let wait_outcome = tokio::select! {
        () = cancel.cancelled() => {
            crate::tools::bash::kill_process_tree(pid);
            let _ = child.kill().await;
            let _ = child.wait().await;
            pipe_cancel.cancel();
            if let Some(t) = stdin_task {
                let _ = t.await;
            }
            let _ = collect_pipe(stdout_task).await;
            let _ = collect_pipe(stderr_task).await;
            return outcome;
        }
        () = tokio::time::sleep_until(deadline) => {
            crate::tools::bash::kill_process_tree(pid);
            let _ = child.kill().await;
            let _ = child.wait().await;
            pipe_cancel.cancel();
            if let Some(t) = stdin_task {
                let _ = t.await;
            }
            let _ = collect_pipe(stdout_task).await;
            let _ = collect_pipe(stderr_task).await;
            outcome.warnings.push(format!(
                "{} hook timed out after {timeout_secs}s and was terminated: `{}`",
                event.as_str(),
                preview_cmd(&hook.command)
            ));
            return outcome;
        }
        res = child.wait() => res,
    };

    // Child exited: stop any remaining stdin write and drain stdout/stderr independently so a
    // detached grandchild holding stderr open never discards a blocking decision on stdout.
    stdin_cancel.cancel();
    if let Some(t) = stdin_task {
        let _ = t.await;
    }
    let (stdout_str, stderr_str) = tokio::join!(
        collect_pipe_with_grace(stdout_task, &stdout_cancel, HOOK_PIPE_DRAIN_GRACE),
        collect_pipe_with_grace(stderr_task, &stderr_cancel, HOOK_PIPE_DRAIN_GRACE),
    );

    let status = match wait_outcome {
        Ok(s) => s,
        Err(err) => {
            outcome.warnings.push(format!(
                "{} hook wait error (`{}`): {err}",
                event.as_str(),
                preview_cmd(&hook.command)
            ));
            return outcome;
        }
    };

    let code = status.code();
    match code {
        Some(0) => {
            let trimmed_stdout = stdout_str.trim();
            if !trimmed_stdout.is_empty()
                && let Ok(parsed) = serde_json::from_str::<HookStdoutJson>(trimmed_stdout)
            {
                if let Some(ctx) = parsed
                    .additional_context
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    outcome.additional_context.push(ctx.to_string());
                }
                if let Some(decision) = parsed.decision.as_deref().map(str::trim)
                    && (decision.eq_ignore_ascii_case("block")
                        || decision.eq_ignore_ascii_case("deny"))
                {
                    let reason = parsed
                        .reason
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("blocked by hook")
                        .to_string();
                    outcome.blocked_reason = Some(reason);
                }
            }
        }
        Some(2) => {
            // Exit code 2 is the standard explicit block signal.
            let reason = extract_block_reason(&stdout_str, &stderr_str);
            outcome.blocked_reason = Some(reason);
        }
        other => {
            let detail = first_non_empty(&[stderr_str.trim(), stdout_str.trim()]);
            let code_label = other
                .map(|c| format!("exit {c}"))
                .unwrap_or_else(|| "terminated by signal".to_string());
            let suffix = if detail.is_empty() {
                String::new()
            } else {
                format!(": {}", truncate_single_line(detail, 240))
            };
            outcome.warnings.push(format!(
                "{} hook failed ({code_label}) for `{}`{suffix}",
                event.as_str(),
                preview_cmd(&hook.command)
            ));
        }
    }

    outcome
}

fn extract_block_reason(stdout: &str, stderr: &str) -> String {
    let trimmed_out = stdout.trim();
    if let Ok(parsed) = serde_json::from_str::<HookStdoutJson>(trimmed_out)
        && let Some(reason) = parsed
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return reason.to_string();
    }
    let detail = first_non_empty(&[stderr.trim(), trimmed_out]);
    if detail.is_empty() {
        "blocked by hook (exit 2)".to_string()
    } else {
        detail.to_string()
    }
}

fn first_non_empty<'a>(candidates: &[&'a str]) -> &'a str {
    candidates
        .iter()
        .copied()
        .find(|s| !s.is_empty())
        .unwrap_or("")
}

async fn read_bounded_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
    cancel: CancellationToken,
) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let res = tokio::select! {
            () = cancel.cancelled() => break,
            r = reader.read(&mut chunk) => r,
        };
        match res {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let remaining = limit.saturating_sub(buf.len());
                if remaining > 0 {
                    buf.extend_from_slice(&chunk[..n.min(remaining)]);
                }
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

async fn collect_pipe(handle: Option<tokio::task::JoinHandle<String>>) -> String {
    match handle {
        Some(h) => h.await.unwrap_or_default(),
        None => String::new(),
    }
}

async fn collect_pipe_with_grace(
    handle: Option<tokio::task::JoinHandle<String>>,
    pipe_cancel: &CancellationToken,
    grace: Duration,
) -> String {
    let Some(mut h) = handle else {
        return String::new();
    };
    tokio::select! {
        res = &mut h => res.unwrap_or_default(),
        () = tokio::time::sleep(grace) => {
            pipe_cancel.cancel();
            match tokio::time::timeout(Duration::from_millis(50), &mut h).await {
                Ok(Ok(captured)) => captured,
                _ => {
                    h.abort();
                    let _ = h.await;
                    String::new()
                }
            }
        }
    }
}

fn preview_cmd(cmd: &str) -> String {
    truncate_single_line(cmd.trim(), 80)
}

fn truncate_single_line(s: &str, max_chars: usize) -> String {
    let compact: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut iter = compact.chars();
    let head: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                c => dp[i - 1][j - 1] && c == t[j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}
