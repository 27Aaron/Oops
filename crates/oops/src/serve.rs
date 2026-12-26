use std::collections::VecDeque;
use std::io::{self, Write as _};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use oops_agent::{LlmProvider, SessionConfig, SessionHandle, spawn_session};
use oops_proto::{ApprovalDecision, Command, Event, ToolCallId};
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const OUTBOUND_CHANNEL_CAPACITY: usize = 256;
const MAX_PENDING_COMMANDS: usize = 64;
const MAX_OUTBOUND_QUEUE: usize = 512;
const MAX_STDIN_LINE_BYTES: usize = 1024 * 1024;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const WRITER_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
enum RpcId {
    Omitted,
    Null,
    Value(Value),
}

impl RpcId {
    fn response_id(&self) -> Option<Value> {
        match self {
            Self::Omitted => None,
            Self::Null => Some(Value::Null),
            Self::Value(v) => Some(v.clone()),
        }
    }

    fn into_value_or_null(self) -> Value {
        match self {
            Self::Omitted | Self::Null => Value::Null,
            Self::Value(v) => v,
        }
    }
}

#[derive(Debug, Serialize)]
struct RpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
struct RpcError {
    code: i32,
    message: String,
}

#[derive(Debug, Serialize)]
struct RpcNotification<'a> {
    jsonrpc: &'static str,
    method: &'static str,
    params: &'a Event,
}

struct PendingCommand {
    id: RpcId,
    cmd: Command,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LineRead {
    Line(Vec<u8>),
    TooLong,
    Eof,
}

pub async fn run_serve(
    provider: Arc<dyn LlmProvider>,
    config: SessionConfig,
) -> Result<ExitCode, String> {
    let handle = spawn_session(provider, config);
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    run_serve_with_io(handle, stdin, stdout, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

pub(crate) async fn run_serve_with_io<R, W, F>(
    mut handle: SessionHandle,
    mut reader: R,
    writer: W,
    ctrl_c: F,
) -> Result<ExitCode, String>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
    F: Future<Output = ()>,
{
    let (out_tx, writer_handle) = spawn_async_writer(writer);
    let mut out_queue: VecDeque<String> = VecDeque::new();
    let mut pending_cmds: VecDeque<PendingCommand> = VecDeque::new();
    let mut pending_approvals: VecDeque<ToolCallId> = VecDeque::new();
    let mut writer_closed = false;
    let mut stdin_closed = false;
    let mut drain_queued = false;
    let mut shutdown_queued = false;
    let mut shutting_down = false;
    let mut shutdown_sent = false;
    let mut actor_closed = false;
    let mut unexpected_actor_exit = false;

    tokio::pin!(ctrl_c);

    loop {
        if stdin_closed && !shutting_down && !drain_queued {
            drain_queued = true;
            // stdin 关闭前已发出的未决审批不会再收到回复，必须在 Drain 前逐一自动拒绝以防死锁。
            while let Some(tool_use_id) = pending_approvals.pop_front() {
                pending_cmds.push_back(PendingCommand {
                    id: RpcId::Omitted,
                    cmd: Command::ApproveTool {
                        tool_use_id,
                        decision: ApprovalDecision::Deny {
                            reason: Some("stdin closed".into()),
                        },
                    },
                });
            }
            pending_cmds.push_back(PendingCommand {
                id: RpcId::Omitted,
                cmd: Command::Drain,
            });
        }

        let can_read_stdin = !stdin_closed
            && !shutting_down
            && !shutdown_queued
            && pending_cmds.len() < MAX_PENDING_COMMANDS
            && out_queue.len() < MAX_OUTBOUND_QUEUE;
        let can_read_events = out_queue.len() < MAX_OUTBOUND_QUEUE;

        tokio::select! {
            _ = out_tx.closed(), if !writer_closed => {
                writer_closed = true;
                shutting_down = true;
                reject_queued_commands(&mut pending_cmds, &mut out_queue, "stdout closed")?;
                break;
            }
            permit = out_tx.reserve(), if !out_queue.is_empty() && !writer_closed => {
                match permit {
                    Ok(permit) => {
                        if let Some(line) = out_queue.pop_front() {
                            permit.send(line);
                        }
                    }
                    Err(_) => {
                        writer_closed = true;
                        shutting_down = true;
                        break;
                    }
                }
            }
            permit = handle.commands.reserve(), if !pending_cmds.is_empty() => {
                match permit {
                    Ok(permit) => {
                        if let Some(pending) = pending_cmds.pop_front() {
                            let is_shutdown = matches!(pending.cmd, Command::Shutdown);
                            if matches!(pending.cmd, Command::Drain) {
                                drain_queued = true;
                            }
                            permit.send(pending.cmd);
                            if let Some(id) = pending.id.response_id() {
                                enqueue_ok(&mut out_queue, id).map_err(|e| e.to_string())?;
                            }
                            if is_shutdown {
                                shutting_down = true;
                                shutdown_sent = true;
                                reject_queued_commands(&mut pending_cmds, &mut out_queue, "server shutting down")?;
                                break;
                            }
                        }
                    }
                    Err(_) => {
                        actor_closed = true;
                        if !shutting_down && !drain_queued {
                            unexpected_actor_exit = true;
                        }
                        reject_queued_commands(&mut pending_cmds, &mut out_queue, "session actor closed")?;
                        break;
                    }
                }
            }
            maybe_event = handle.events.recv(), if can_read_events => {
                match maybe_event {
                    Some(event) => {
                        enqueue_notification(&mut out_queue, &event).map_err(|e| e.to_string())?;
                        match &event {
                            Event::ApprovalRequired { tool_use_id, .. } => {
                                if stdin_closed {
                                    pending_cmds.push_back(PendingCommand {
                                        id: RpcId::Omitted,
                                        cmd: Command::ApproveTool {
                                            tool_use_id: tool_use_id.clone(),
                                            decision: ApprovalDecision::Deny {
                                                reason: Some("stdin closed".into()),
                                            },
                                        },
                                    });
                                } else {
                                    pending_approvals.push_back(tool_use_id.clone());
                                }
                            }
                            Event::ToolExecutionCompleted { id, .. } => {
                                pending_approvals.retain(|pid| pid != id);
                            }
                            Event::TurnCompleted { .. } | Event::Error { .. } => {
                                pending_approvals.clear();
                            }
                            _ => {}
                        }
                    }
                    None => {
                        actor_closed = true;
                        if !shutting_down && !drain_queued {
                            unexpected_actor_exit = true;
                        }
                        break;
                    }
                }
            }
            read_res = read_bounded_line(&mut reader, MAX_STDIN_LINE_BYTES), if can_read_stdin => {
                match read_res {
                    Ok(LineRead::Eof) => {
                        stdin_closed = true;
                    }
                    Ok(LineRead::TooLong) => {
                        enqueue_error(
                            &mut out_queue,
                            Value::Null,
                            -32700,
                            &format!("request line exceeds {MAX_STDIN_LINE_BYTES} byte limit"),
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    Ok(LineRead::Line(bytes)) => {
                        let line = match String::from_utf8(bytes) {
                            Ok(s) => s,
                            Err(err) => {
                                enqueue_error(
                                    &mut out_queue,
                                    Value::Null,
                                    -32700,
                                    &format!("parse error: invalid UTF-8: {err}"),
                                )
                                .map_err(|e| e.to_string())?;
                                continue;
                            }
                        };
                        if line.trim().is_empty() {
                            continue;
                        }
                        match parse_rpc_command(&line) {
                            Ok((id, cmd)) => {
                                if let Command::ApproveTool { ref tool_use_id, .. } = cmd {
                                    pending_approvals.retain(|pid| pid != tool_use_id);
                                }
                                if matches!(cmd, Command::Shutdown) {
                                    shutdown_queued = true;
                                }
                                pending_cmds.push_back(PendingCommand { id, cmd });
                            }
                            Err(err) => {
                                if let Some(resp_id) = err.response_id() {
                                    enqueue_error(&mut out_queue, resp_id, err.code, &err.message)
                                        .map_err(|e| e.to_string())?;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        let _ = writeln!(io::stderr(), "error: stdin read failed: {err}");
                        stdin_closed = true;
                    }
                }
            }
            _ = &mut ctrl_c => {
                shutting_down = true;
                reject_queued_commands(&mut pending_cmds, &mut out_queue, "server shutting down")?;
                break;
            }
        }
    }

    if shutting_down && !actor_closed {
        drain_on_shutdown(
            &mut handle,
            &out_tx,
            &mut out_queue,
            &mut writer_closed,
            shutdown_sent,
        )
        .await;
    } else if !writer_closed {
        while let Ok(event) = handle.events.try_recv() {
            let _ = enqueue_notification(&mut out_queue, &event);
        }
    }

    let writer_res = flush_writer(out_tx, out_queue, writer_handle, writer_closed).await;
    handle.wait_quiescent(SHUTDOWN_DRAIN_TIMEOUT).await;
    if unexpected_actor_exit {
        let _ = writeln!(io::stderr(), "error: session actor terminated unexpectedly");
        return Ok(ExitCode::FAILURE);
    }
    writer_res?;
    Ok(ExitCode::SUCCESS)
}

fn reject_queued_commands(
    pending_cmds: &mut VecDeque<PendingCommand>,
    out_queue: &mut VecDeque<String>,
    reason: &str,
) -> Result<(), String> {
    while let Some(pending) = pending_cmds.pop_front() {
        if let Some(id) = pending.id.response_id() {
            enqueue_error(out_queue, id, -32000, reason).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

async fn drain_on_shutdown(
    handle: &mut SessionHandle,
    out_tx: &mpsc::Sender<String>,
    out_queue: &mut VecDeque<String>,
    writer_closed: &mut bool,
    mut shutdown_sent: bool,
) {
    let mut events_closed = false;
    let _ = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
        loop {
            if shutdown_sent && events_closed && (out_queue.is_empty() || *writer_closed) {
                break;
            }
            tokio::select! {
                _ = out_tx.closed(), if !*writer_closed => {
                    *writer_closed = true;
                    out_queue.clear();
                }
                permit = handle.commands.reserve(), if !shutdown_sent => {
                    shutdown_sent = true;
                    if let Ok(permit) = permit {
                        permit.send(Command::Shutdown);
                    }
                }
                permit = out_tx.reserve(), if !out_queue.is_empty() && !*writer_closed => {
                    match permit {
                        Ok(permit) => {
                            if let Some(line) = out_queue.pop_front() {
                                permit.send(line);
                            }
                        }
                        Err(_) => {
                            *writer_closed = true;
                            out_queue.clear();
                        }
                    }
                }
                // 关机期间无条件排空 Actor 事件，防止满队列反向阻塞 Command::Shutdown 送达。
                maybe_event = handle.events.recv(), if !events_closed => {
                    match maybe_event {
                        Some(event) => {
                            if !*writer_closed && out_queue.len() < MAX_OUTBOUND_QUEUE {
                                let _ = enqueue_notification(out_queue, &event);
                            }
                        }
                        None => {
                            events_closed = true;
                        }
                    }
                }
            }
        }
    })
    .await;
}

/// 读取一行（不含 `\n`）；超过 `max_bytes` 时丢弃至换行符并返回 `TooLong`。
pub(crate) async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<LineRead> {
    let mut buf = Vec::new();
    let mut exceeded = false;
    let mut saw_any = false;

    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if !saw_any {
                return Ok(LineRead::Eof);
            }
            return Ok(if exceeded {
                LineRead::TooLong
            } else {
                LineRead::Line(buf)
            });
        }
        saw_any = true;

        let (take, found_newline) = match available.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (available.len(), false),
        };

        if !exceeded {
            let content_len = if found_newline { take - 1 } else { take };
            let slice = &available[..content_len];
            if buf.len().saturating_add(slice.len()) > max_bytes {
                exceeded = true;
                buf.clear();
            } else {
                buf.extend_from_slice(slice);
            }
        }

        reader.consume(take);

        if found_newline {
            if !exceeded && buf.ends_with(b"\r") {
                buf.pop();
            }
            return Ok(if exceeded {
                LineRead::TooLong
            } else {
                LineRead::Line(buf)
            });
        }
    }
}

fn spawn_async_writer<W>(
    mut writer: W,
) -> (
    mpsc::Sender<String>,
    tokio::task::JoinHandle<io::Result<()>>,
)
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<String>(OUTBOUND_CHANNEL_CAPACITY);
    let handle = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            writer.write_all(line.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
        }
        Ok(())
    });
    (tx, handle)
}

async fn flush_writer(
    out_tx: mpsc::Sender<String>,
    mut out_queue: VecDeque<String>,
    mut writer_handle: tokio::task::JoinHandle<io::Result<()>>,
    writer_closed: bool,
) -> Result<(), String> {
    if !writer_closed {
        let _ = tokio::time::timeout(WRITER_FLUSH_TIMEOUT, async {
            while let Some(line) = out_queue.pop_front() {
                if out_tx.send(line).await.is_err() {
                    break;
                }
            }
        })
        .await;
    }
    drop(out_tx);
    match tokio::time::timeout(WRITER_FLUSH_TIMEOUT, &mut writer_handle).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(err))) => {
            if writer_closed && err.kind() == io::ErrorKind::BrokenPipe {
                Ok(())
            } else {
                Err(format!("stdout write error: {err}"))
            }
        }
        Ok(Err(err)) => Err(format!("stdout writer panicked: {err}")),
        Err(_) => {
            writer_handle.abort();
            let _ = writer_handle.await;
            Err("stdout writer flush timed out".to_owned())
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RpcParseError {
    id: RpcId,
    code: i32,
    message: String,
    /// JSON-RPC 2.0 要求 `-32700` 与 `-32600` 在缺失 `id` 时也以 `id: null` 回复错误。
    force_response: bool,
}

impl RpcParseError {
    fn response_id(&self) -> Option<Value> {
        if self.force_response {
            Some(self.id.clone().into_value_or_null())
        } else {
            self.id.response_id()
        }
    }
}

fn parse_rpc_command(line: &str) -> Result<(RpcId, Command), RpcParseError> {
    let raw: Value = serde_json::from_str(line).map_err(|err| RpcParseError {
        id: RpcId::Null,
        code: -32700,
        message: format!("parse error: {err}"),
        force_response: true,
    })?;

    let Value::Object(mut obj) = raw else {
        return Err(RpcParseError {
            id: RpcId::Null,
            code: -32600,
            message: "invalid request: expected JSON object".to_owned(),
            force_response: true,
        });
    };

    let id = match obj.remove("id") {
        None => RpcId::Omitted,
        Some(Value::Null) => RpcId::Null,
        Some(v @ Value::String(_)) | Some(v @ Value::Number(_)) => RpcId::Value(v),
        Some(_) => {
            return Err(RpcParseError {
                id: RpcId::Null,
                code: -32600,
                message: "invalid request: id must be a string, number, or null".to_owned(),
                force_response: true,
            });
        }
    };

    match obj.remove("jsonrpc") {
        Some(Value::String(version)) if version == "2.0" => {}
        _ => {
            return Err(RpcParseError {
                id,
                code: -32600,
                message: "invalid request: jsonrpc must be \"2.0\"".to_owned(),
                force_response: true,
            });
        }
    }

    let method = match obj.remove("method") {
        Some(Value::String(m)) => m,
        _ => {
            return Err(RpcParseError {
                id,
                code: -32600,
                message: "invalid request: method must be a string".to_owned(),
                force_response: true,
            });
        }
    };

    let params = obj.remove("params").unwrap_or(Value::Null);
    if !obj.is_empty() {
        return Err(RpcParseError {
            id,
            code: -32600,
            message: "invalid request: unexpected top-level field".to_owned(),
            force_response: true,
        });
    }

    let cmd = if method == "command" {
        serde_json::from_value::<Command>(params).map_err(|err| RpcParseError {
            id: id.clone(),
            code: -32602,
            message: format!("invalid params: {err}"),
            force_response: false,
        })?
    } else if Command::is_known_tag(&method) {
        let mut map = match params {
            Value::Null => Map::new(),
            Value::Object(map) => map,
            _ => {
                return Err(RpcParseError {
                    id,
                    code: -32602,
                    message: "invalid params: expected JSON object or null".to_owned(),
                    force_response: false,
                });
            }
        };
        if map.contains_key("type") {
            return Err(RpcParseError {
                id,
                code: -32602,
                message: "invalid params: shorthand params must not specify `type`".to_owned(),
                force_response: false,
            });
        }
        map.insert("type".to_owned(), Value::String(method));
        serde_json::from_value::<Command>(Value::Object(map)).map_err(|err| RpcParseError {
            id: id.clone(),
            code: -32602,
            message: format!("invalid params: {err}"),
            force_response: false,
        })?
    } else {
        return Err(RpcParseError {
            id,
            code: -32601,
            message: format!("method not found: {method}"),
            force_response: false,
        });
    };

    Ok((id, cmd))
}

fn format_ok(id: Value) -> io::Result<String> {
    let resp = RpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(serde_json::json!({ "accepted": true })),
        error: None,
    };
    serde_json::to_string(&resp).map_err(io::Error::other)
}

fn format_error(id: Value, code: i32, message: &str) -> io::Result<String> {
    let resp = RpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(RpcError {
            code,
            message: message.to_owned(),
        }),
    };
    serde_json::to_string(&resp).map_err(io::Error::other)
}

fn format_notification(event: &Event) -> io::Result<String> {
    let notif = RpcNotification {
        jsonrpc: "2.0",
        method: "event",
        params: event,
    };
    serde_json::to_string(&notif).map_err(io::Error::other)
}

fn enqueue_ok(queue: &mut VecDeque<String>, id: Value) -> io::Result<()> {
    queue.push_back(format_ok(id)?);
    Ok(())
}

fn enqueue_error(
    queue: &mut VecDeque<String>,
    id: Value,
    code: i32,
    message: &str,
) -> io::Result<()> {
    queue.push_back(format_error(id, code, message)?);
    Ok(())
}

fn enqueue_notification(queue: &mut VecDeque<String>, event: &Event) -> io::Result<()> {
    queue.push_back(format_notification(event)?);
    Ok(())
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;
