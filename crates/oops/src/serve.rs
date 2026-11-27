use std::collections::VecDeque;
use std::io::{self, Write as _};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use oops_agent::{LlmProvider, SessionConfig, SessionHandle, spawn_session};
use oops_proto::{ApprovalDecision, Command, Event};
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

const KNOWN_SHORTHAND_METHODS: &[&str] = &[
    "prompt",
    "steer",
    "follow_up",
    "approve_tool",
    "set_permission_mode",
    "compact",
    "tree",
    "fork",
    "cancel",
    "shutdown",
];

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
enum LineRead {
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
    F: std::future::Future<Output = ()>,
{
    let (out_tx, writer_handle) = spawn_async_writer(writer);
    let mut out_queue: VecDeque<String> = VecDeque::new();
    let mut pending_cmds: VecDeque<PendingCommand> = VecDeque::new();
    let mut writer_closed = false;
    let mut stdin_closed = false;
    let mut shutting_down = false;
    let mut shutdown_sent = false;
    let mut active_turn = false;
    let mut queued_turns: usize = 0;
    let mut pending_idle_ops: usize = 0;
    let mut unexpected_actor_exit = false;

    tokio::pin!(ctrl_c);

    loop {
        if stdin_closed
            && !shutting_down
            && pending_cmds.is_empty()
            && !active_turn
            && queued_turns == 0
            && pending_idle_ops == 0
        {
            shutting_down = true;
            pending_cmds.push_back(PendingCommand {
                id: RpcId::Omitted,
                cmd: Command::Shutdown,
            });
        }

        let can_read_stdin = !stdin_closed
            && !shutting_down
            && pending_cmds.len() < MAX_PENDING_COMMANDS
            && out_queue.len() < MAX_OUTBOUND_QUEUE;
        let can_read_events = out_queue.len() < MAX_OUTBOUND_QUEUE;

        tokio::select! {
            permit = out_tx.reserve(), if !out_queue.is_empty() && !writer_closed => {
                match permit {
                    Ok(permit) => {
                        if let Some(line) = out_queue.pop_front() {
                            permit.send(line);
                        }
                    }
                    Err(_) => {
                        writer_closed = true;
                        break;
                    }
                }
            }
            permit = handle.commands.reserve(), if !pending_cmds.is_empty() => {
                match permit {
                    Ok(permit) => {
                        if let Some(pending) = pending_cmds.pop_front() {
                            let is_shutdown = matches!(pending.cmd, Command::Shutdown);
                            permit.send(pending.cmd);
                            if let Some(id) = pending.id.response_id() {
                                enqueue_ok(&mut out_queue, id).map_err(|e| e.to_string())?;
                            }
                            if is_shutdown {
                                shutting_down = true;
                                shutdown_sent = true;
                                break;
                            }
                        }
                    }
                    Err(_) => {
                        if !shutting_down {
                            unexpected_actor_exit = true;
                        }
                        while let Some(pending) = pending_cmds.pop_front() {
                            if let Some(id) = pending.id.response_id() {
                                enqueue_error(&mut out_queue, id, -32000, "session actor closed")
                                    .map_err(|e| e.to_string())?;
                            }
                        }
                        break;
                    }
                }
            }
            maybe_event = handle.events.recv(), if can_read_events => {
                match maybe_event {
                    Some(event) => {
                        enqueue_notification(&mut out_queue, &event).map_err(|e| e.to_string())?;
                        match &event {
                            Event::TurnStarted { .. } => {
                                active_turn = true;
                                queued_turns = queued_turns.saturating_sub(1);
                            }
                            Event::TurnCompleted { .. } => {
                                active_turn = false;
                            }
                            Event::Error { .. } => {
                                if active_turn {
                                    active_turn = false;
                                    queued_turns = 0;
                                } else {
                                    pending_idle_ops = pending_idle_ops.saturating_sub(1);
                                }
                            }
                            Event::Compacted { .. }
                            | Event::SessionTree { .. }
                            | Event::BranchSwitched { .. } => {
                                if !active_turn {
                                    pending_idle_ops = pending_idle_ops.saturating_sub(1);
                                }
                            }
                            Event::ApprovalRequired { tool_use_id, .. } if stdin_closed => {
                                pending_cmds.push_back(PendingCommand {
                                    id: RpcId::Omitted,
                                    cmd: Command::ApproveTool {
                                        tool_use_id: tool_use_id.clone(),
                                        decision: ApprovalDecision::Deny {
                                            reason: Some("stdin closed".into()),
                                        },
                                    },
                                });
                            }
                            _ => {}
                        }
                    }
                    None => {
                        if !shutting_down {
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
                                match &cmd {
                                    Command::Prompt { .. } | Command::FollowUp { .. } => {
                                        queued_turns += 1;
                                    }
                                    Command::Steer { .. }
                                        if !active_turn && queued_turns == 0 =>
                                    {
                                        queued_turns += 1;
                                    }
                                    Command::Compact
                                    | Command::Tree
                                    | Command::Fork { .. }
                                        if !active_turn && queued_turns == 0 =>
                                    {
                                        pending_idle_ops += 1;
                                    }
                                    _ => {}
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
                break;
            }
        }
    }

    if shutting_down && !writer_closed {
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
    if unexpected_actor_exit {
        let _ = writeln!(io::stderr(), "error: session actor terminated unexpectedly");
        return Ok(ExitCode::FAILURE);
    }
    writer_res?;
    Ok(ExitCode::SUCCESS)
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
            if events_closed && (out_queue.is_empty() || *writer_closed) {
                break;
            }
            tokio::select! {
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
                            break;
                        }
                    }
                }
                maybe_event = handle.events.recv(), if !events_closed && out_queue.len() < MAX_OUTBOUND_QUEUE => {
                    match maybe_event {
                        Some(event) => {
                            if enqueue_notification(out_queue, &event).is_err() {
                                break;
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

/// 按单行字节上限读取一行（含 `\n` 前内容），超限时丢弃至下一个换行符避免无界内存增长。
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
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
    writer_handle: tokio::task::JoinHandle<io::Result<()>>,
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
    match tokio::time::timeout(WRITER_FLUSH_TIMEOUT, writer_handle).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(err))) => Err(format!("stdout write error: {err}")),
        Ok(Err(err)) => Err(format!("stdout writer panicked: {err}")),
        Err(_) => Ok(()),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RpcParseError {
    id: RpcId,
    code: i32,
    message: String,
    /// `-32700` 与 `-32600` 按 JSON-RPC 2.0 必须返回错误响应（即便 `id` 缺失也以 `null` 回复）。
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

    match obj.get("jsonrpc") {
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

    let cmd = if method == "command" {
        serde_json::from_value::<Command>(params).map_err(|err| RpcParseError {
            id: id.clone(),
            code: -32602,
            message: format!("invalid params: {err}"),
            force_response: false,
        })?
    } else if KNOWN_SHORTHAND_METHODS.contains(&method.as_str()) {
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
mod tests {
    use oops_proto::{StopReason, TokenUsage, TurnId};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn parses_command_envelope_and_method_shorthand() {
        let (id1, cmd1) = parse_rpc_command(
            r#"{"jsonrpc":"2.0","id":1,"method":"command","params":{"type":"prompt","text":"hi"}}"#,
        )
        .unwrap();
        assert_eq!(id1, RpcId::Value(Value::from(1)));
        assert_eq!(cmd1, Command::Prompt { text: "hi".into() });

        let (id2, cmd2) =
            parse_rpc_command(r#"{"jsonrpc":"2.0","id":"a","method":"cancel"}"#).unwrap();
        assert_eq!(id2, RpcId::Value(Value::from("a")));
        assert_eq!(cmd2, Command::Cancel);

        let (id3, cmd3) =
            parse_rpc_command(r#"{"jsonrpc":"2.0","id":null,"method":"compact"}"#).unwrap();
        assert_eq!(id3, RpcId::Null);
        assert_eq!(id3.response_id(), Some(Value::Null));
        assert_eq!(cmd3, Command::Compact);

        let (id4, cmd4) = parse_rpc_command(r#"{"jsonrpc":"2.0","method":"tree"}"#).unwrap();
        assert_eq!(id4, RpcId::Omitted);
        assert_eq!(id4.response_id(), None);
        assert_eq!(cmd4, Command::Tree);
    }

    #[test]
    fn distinguishes_jsonrpc_error_codes_and_preserves_id() {
        let err_parse = parse_rpc_command("{not json").unwrap_err();
        assert_eq!(err_parse.code, -32700);
        assert_eq!(err_parse.response_id(), Some(Value::Null));

        let err_non_obj = parse_rpc_command("[1,2,3]").unwrap_err();
        assert_eq!(err_non_obj.code, -32600);
        assert_eq!(err_non_obj.response_id(), Some(Value::Null));

        let err_ver =
            parse_rpc_command(r#"{"jsonrpc":"1.0","id":7,"method":"cancel"}"#).unwrap_err();
        assert_eq!(err_ver.code, -32600);
        assert_eq!(err_ver.response_id(), Some(Value::from(7)));

        let err_bad_id =
            parse_rpc_command(r#"{"jsonrpc":"2.0","id":true,"method":"cancel"}"#).unwrap_err();
        assert_eq!(err_bad_id.code, -32600);
        assert_eq!(err_bad_id.response_id(), Some(Value::Null));

        let err_missing_method = parse_rpc_command(r#"{"jsonrpc":"2.0","id":"x"}"#).unwrap_err();
        assert_eq!(err_missing_method.code, -32600);
        assert_eq!(err_missing_method.response_id(), Some(Value::from("x")));

        let err_unknown =
            parse_rpc_command(r#"{"jsonrpc":"2.0","id":9,"method":"nonexistent"}"#).unwrap_err();
        assert_eq!(err_unknown.code, -32601);
        assert_eq!(err_unknown.response_id(), Some(Value::from(9)));

        let err_unknown_notif =
            parse_rpc_command(r#"{"jsonrpc":"2.0","method":"nonexistent"}"#).unwrap_err();
        assert_eq!(err_unknown_notif.code, -32601);
        assert_eq!(err_unknown_notif.response_id(), None);

        let err_params =
            parse_rpc_command(r#"{"jsonrpc":"2.0","id":10,"method":"prompt","params":{}}"#)
                .unwrap_err();
        assert_eq!(err_params.code, -32602);
        assert_eq!(err_params.response_id(), Some(Value::from(10)));

        let err_params_notif =
            parse_rpc_command(r#"{"jsonrpc":"2.0","method":"prompt","params":"bad"}"#).unwrap_err();
        assert_eq!(err_params_notif.code, -32602);
        assert_eq!(err_params_notif.response_id(), None);
    }

    #[test]
    fn formats_event_notification_and_responses() {
        let line = format_notification(&Event::TextDelta {
            text: "hello".into(),
        })
        .unwrap();
        assert!(line.contains(r#""jsonrpc":"2.0""#));
        assert!(line.contains(r#""method":"event""#));
        assert!(line.contains(r#""type":"text_delta""#));
    }

    #[tokio::test]
    async fn bounded_line_reader_handles_oversize_and_normal_lines() {
        let data = b"ok\n0123456789abcdef\nafter\n";
        let mut reader = BufReader::new(&data[..]);
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Line(b"ok".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::TooLong
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Line(b"after".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Eof
        );
    }

    #[tokio::test]
    async fn invalid_utf8_and_oversize_return_parse_error_and_keep_serving() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let (event_tx, event_rx) = mpsc::channel(8);
        let handle = SessionHandle {
            commands: cmd_tx,
            events: event_rx,
        };

        let (mut stdin_writer, stdin_reader) = tokio::io::duplex(2 * 1024 * 1024);
        let (stdout_writer, mut stdout_reader) = tokio::io::duplex(64 * 1024);

        let actor = tokio::spawn(async move {
            let _keep_events = event_tx;
            while let Some(cmd) = cmd_rx.recv().await {
                if matches!(cmd, Command::Shutdown) {
                    break;
                }
            }
        });

        let serve_task = tokio::spawn(async move {
            run_serve_with_io(
                handle,
                BufReader::new(stdin_reader),
                stdout_writer,
                std::future::pending::<()>(),
            )
            .await
        });

        // 1) 非法 UTF-8 行
        stdin_writer.write_all(b"\xff\xfe\n").await.unwrap();
        // 2) 超限行（> 1 MiB）
        let huge = vec![b'a'; MAX_STDIN_LINE_BYTES + 16];
        stdin_writer.write_all(&huge).await.unwrap();
        stdin_writer.write_all(b"\n").await.unwrap();
        // 3) 省略 id 的 Notification（不应产生任何响应）
        stdin_writer
            .write_all(br#"{"jsonrpc":"2.0","method":"cancel"}"#)
            .await
            .unwrap();
        stdin_writer.write_all(b"\n").await.unwrap();
        // 4) 显式 id: null（必须返回 id: null 响应）
        stdin_writer
            .write_all(br#"{"jsonrpc":"2.0","id":null,"method":"shutdown"}"#)
            .await
            .unwrap();
        stdin_writer.write_all(b"\n").await.unwrap();
        stdin_writer.shutdown().await.unwrap();

        let read_out = tokio::spawn(async move {
            let mut out = String::new();
            stdout_reader.read_to_string(&mut out).await.unwrap();
            out
        });

        let exit = serve_task.await.unwrap().unwrap();
        assert_eq!(exit, ExitCode::SUCCESS);
        actor.await.unwrap();

        let out = read_out.await.unwrap();
        let responses: Vec<Value> = out
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect();
        assert_eq!(responses.len(), 3);
        assert_eq!(responses[0]["error"]["code"], -32700);
        assert_eq!(responses[0]["id"], Value::Null);
        assert_eq!(responses[1]["error"]["code"], -32700);
        assert_eq!(responses[1]["id"], Value::Null);
        assert_eq!(responses[2]["id"], Value::Null);
        assert_eq!(responses[2]["result"]["accepted"], true);
    }

    #[tokio::test]
    async fn stdin_eof_waits_for_active_turn_and_drains_tail_events() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let (event_tx, event_rx) = mpsc::channel(8);
        let handle = SessionHandle {
            commands: cmd_tx,
            events: event_rx,
        };

        let (mut stdin_writer, stdin_reader) = tokio::io::duplex(64 * 1024);
        let (stdout_writer, mut stdout_reader) = tokio::io::duplex(64 * 1024);

        let actor = tokio::spawn(async move {
            let cmd = cmd_rx.recv().await.unwrap();
            assert_eq!(cmd, Command::Prompt { text: "hi".into() });
            event_tx
                .send(Event::TurnStarted {
                    turn_id: TurnId::new("t1"),
                })
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            event_tx
                .send(Event::Warning {
                    message: "non-fatal warning".into(),
                })
                .await
                .unwrap();
            event_tx
                .send(Event::TextDelta {
                    text: "hello!".into(),
                })
                .await
                .unwrap();
            event_tx
                .send(Event::TurnCompleted {
                    turn_id: TurnId::new("t1"),
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                })
                .await
                .unwrap();
            let shutdown = cmd_rx.recv().await.unwrap();
            assert_eq!(shutdown, Command::Shutdown);
            // 模拟收到 Shutdown 后仍有尾事件
            event_tx
                .send(Event::TextDelta {
                    text: "tail".into(),
                })
                .await
                .unwrap();
        });

        let serve_task = tokio::spawn(async move {
            run_serve_with_io(
                handle,
                BufReader::new(stdin_reader),
                stdout_writer,
                std::future::pending::<()>(),
            )
            .await
        });

        stdin_writer
            .write_all(br#"{"jsonrpc":"2.0","id":1,"method":"prompt","params":{"text":"hi"}}"#)
            .await
            .unwrap();
        stdin_writer.write_all(b"\n").await.unwrap();
        stdin_writer.shutdown().await.unwrap();

        let read_out = tokio::spawn(async move {
            let mut out = String::new();
            stdout_reader.read_to_string(&mut out).await.unwrap();
            out
        });

        let exit = serve_task.await.unwrap().unwrap();
        assert_eq!(exit, ExitCode::SUCCESS);
        actor.await.unwrap();

        let out = read_out.await.unwrap();
        assert!(out.contains("non-fatal warning"));
        assert!(out.contains("hello!"));
        assert!(out.contains("turn_completed"));
        assert!(out.contains("tail"));
    }

    #[tokio::test]
    async fn unexpected_actor_close_returns_failure_exit_code() {
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (event_tx, event_rx) = mpsc::channel(8);
        let handle = SessionHandle {
            commands: cmd_tx,
            events: event_rx,
        };
        drop(event_tx);

        let (_stdin_writer, stdin_reader) = tokio::io::duplex(64);
        let (stdout_writer, _stdout_reader) = tokio::io::duplex(64);

        let exit = run_serve_with_io(
            handle,
            BufReader::new(stdin_reader),
            stdout_writer,
            std::future::pending::<()>(),
        )
        .await
        .unwrap();
        assert_eq!(exit, ExitCode::FAILURE);
    }

    #[tokio::test]
    async fn bounded_channels_do_not_deadlock_under_bidirectional_backpressure() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(2);
        let (event_tx, event_rx) = mpsc::channel(2);
        let handle = SessionHandle {
            commands: cmd_tx,
            events: event_rx,
        };

        let (mut stdin_writer, stdin_reader) = tokio::io::duplex(64 * 1024);
        let (stdout_writer, mut stdout_reader) = tokio::io::duplex(64 * 1024);

        let actor = tokio::spawn(async move {
            for i in 0..16 {
                event_tx
                    .send(Event::TextDelta {
                        text: format!("pre-{i}"),
                    })
                    .await
                    .unwrap();
            }
            let mut received = 0usize;
            while let Some(cmd) = cmd_rx.recv().await {
                if matches!(cmd, Command::Shutdown) {
                    break;
                }
                received += 1;
                event_tx
                    .send(Event::TextDelta {
                        text: format!("ack-{received}"),
                    })
                    .await
                    .unwrap();
            }
            received
        });

        let serve_task = tokio::spawn(async move {
            run_serve_with_io(
                handle,
                BufReader::new(stdin_reader),
                stdout_writer,
                std::future::pending::<()>(),
            )
            .await
        });

        let mut payload = String::new();
        for i in 0..12 {
            payload.push_str(&format!(
                r#"{{"jsonrpc":"2.0","id":{i},"method":"cancel"}}"#
            ));
            payload.push('\n');
        }
        payload.push_str(r#"{"jsonrpc":"2.0","id":99,"method":"shutdown"}"#);
        payload.push('\n');
        stdin_writer.write_all(payload.as_bytes()).await.unwrap();
        stdin_writer.shutdown().await.unwrap();

        let read_out = tokio::spawn(async move {
            let mut out = String::new();
            stdout_reader.read_to_string(&mut out).await.unwrap();
            out
        });

        let serve_res = tokio::time::timeout(Duration::from_secs(5), serve_task)
            .await
            .expect("serve should not deadlock")
            .unwrap()
            .unwrap();
        assert_eq!(serve_res, ExitCode::SUCCESS);

        let received = actor.await.unwrap();
        assert_eq!(received, 12);

        let out = read_out.await.unwrap();
        assert!(out.contains("pre-15"));
        assert!(out.contains(r#""id":99"#));
    }
}
