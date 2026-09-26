use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio_util::sync::CancellationToken;

use super::{
    JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, MAX_MCP_RESPONSE_BYTES,
    response_matches_id, unwrap_rpc_response,
};

pub(super) struct StdioMcpClient {
    child: Child,
    pid: Option<u32>,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl StdioMcpClient {
    pub(super) fn spawn(
        workspace_root: &Path,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        crate::tools::bash::scrub_provider_env_vars(&mut cmd);
        for (k, v) in env {
            cmd.env(k, v);
        }
        crate::tools::bash::configure_process_group(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|err| format!("failed to spawn stdio MCP command `{command}`: {err}"))?;
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "stdio MCP child missing stdin pipe".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "stdio MCP child missing stdout pipe".to_string())?;

        Ok(Self {
            child,
            pid,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
        })
    }

    pub(super) async fn send_request(
        &mut self,
        id: u64,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Value, String> {
        let req = JsonRpcRequest {
            jsonrpc: "2.0",
            id,
            method,
            params,
        };
        let mut line = serde_json::to_vec(&req).map_err(|e| format!("encode request: {e}"))?;
        line.push(b'\n');

        let deadline = tokio::time::Instant::now() + timeout;
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("stdio MCP stdin closed".to_string());
        };
        write_line_bounded(stdin, &line, method, deadline, &cancel).await?;

        let mut buf = Vec::new();
        loop {
            let read_res = tokio::select! {
                () = cancel.cancelled() => return Err("MCP request cancelled".to_string()),
                () = tokio::time::sleep_until(deadline) => {
                    return Err(format!("MCP request `{method}` timed out after {}s", timeout.as_secs()));
                }
                res = read_bounded_line(&mut self.stdout, &mut buf, MAX_MCP_RESPONSE_BYTES) => res,
            };
            let n = read_res?;
            if n == 0 {
                return Err("stdio MCP server closed stdout unexpectedly".to_string());
            }
            let text = String::from_utf8_lossy(&buf);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(trimmed) else {
                // Skip non-JSON diagnostic lines or notifications without crashing.
                continue;
            };
            if response_matches_id(&resp, id) {
                return unwrap_rpc_response(resp);
            }
        }
    }

    pub(super) async fn send_notification(
        &mut self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<(), String> {
        let notif = JsonRpcNotification {
            jsonrpc: "2.0",
            method,
            params,
        };
        let mut line = serde_json::to_vec(&notif).map_err(|e| format!("encode notify: {e}"))?;
        line.push(b'\n');
        let deadline = tokio::time::Instant::now() + timeout;
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("stdio MCP stdin closed".to_string());
        };
        write_line_bounded(stdin, &line, method, deadline, &cancel).await
    }

    pub(super) async fn shutdown(&mut self) {
        self.stdin.take();
        crate::tools::bash::kill_process_tree(self.pid);
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

async fn write_line_bounded(
    stdin: &mut ChildStdin,
    line: &[u8],
    method: &str,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<(), String> {
    tokio::select! {
        () = cancel.cancelled() => Err("MCP request cancelled".to_string()),
        () = tokio::time::sleep_until(deadline) => {
            Err(format!("MCP write for `{method}` timed out"))
        }
        res = async {
            stdin
                .write_all(line)
                .await
                .map_err(|e| format!("write to stdio MCP stdin failed: {e}"))?;
            stdin
                .flush()
                .await
                .map_err(|e| format!("flush stdio MCP stdin failed: {e}"))
        } => res,
    }
}

/// Reads a single newline-delimited frame from `reader` without buffering more than `max_bytes`.
async fn read_bounded_line(
    reader: &mut BufReader<ChildStdout>,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, String> {
    out.clear();
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|e| format!("read from stdio MCP stdout failed: {e}"))?;
        if available.is_empty() {
            return Ok(out.len());
        }
        if let Some(nl) = available.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if out.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                return Err(format!(
                    "stdio MCP response exceeded maximum size ({max_bytes} bytes)"
                ));
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(out.len());
        }
        let avail_len = available.len();
        if out.len().saturating_add(avail_len) > max_bytes {
            reader.consume(avail_len);
            return Err(format!(
                "stdio MCP response exceeded maximum size ({max_bytes} bytes)"
            ));
        }
        out.extend_from_slice(available);
        reader.consume(avail_len);
    }
}
