use std::collections::VecDeque;
use std::io;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use oops_agent::{LlmProvider, SessionConfig, SessionHandle, spawn_session};
use oops_proto::{Command, Event};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const OUTBOUND_CHANNEL_CAPACITY: usize = 256;
const MAX_PENDING_COMMANDS: usize = 64;
const MAX_OUTBOUND_QUEUE: usize = 512;
const WRITER_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Deserialize)]
struct RpcRequest {
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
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
    id: Option<Value>,
    cmd: Command,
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

async fn run_serve_with_io<R, W, F>(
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
    let mut line_buf = String::new();
    let mut writer_closed = false;

    tokio::pin!(ctrl_c);

    loop {
        let can_read_stdin =
            pending_cmds.len() < MAX_PENDING_COMMANDS && out_queue.len() < MAX_OUTBOUND_QUEUE;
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
                            if let Some(id) = pending.id {
                                enqueue_ok(&mut out_queue, id).map_err(|e| e.to_string())?;
                            }
                            if is_shutdown {
                                break;
                            }
                        }
                    }
                    Err(_) => {
                        while let Some(pending) = pending_cmds.pop_front() {
                            if let Some(id) = pending.id {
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
                    }
                    None => break,
                }
            }
            read_res = reader.read_line(&mut line_buf), if can_read_stdin => {
                match read_res {
                    Ok(0) => {
                        let _ = handle.commands.try_send(Command::Shutdown);
                        break;
                    }
                    Ok(_) => {
                        let line = std::mem::take(&mut line_buf);
                        if line.trim().is_empty() {
                            continue;
                        }
                        match parse_rpc_command(&line) {
                            Ok((id, cmd)) => {
                                pending_cmds.push_back(PendingCommand { id, cmd });
                            }
                            Err(err) => {
                                enqueue_error(
                                    &mut out_queue,
                                    err.id.unwrap_or(Value::Null),
                                    err.code,
                                    &err.message,
                                )
                                .map_err(|e| e.to_string())?;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            _ = &mut ctrl_c => {
                let _ = handle.commands.try_send(Command::Shutdown);
                break;
            }
        }
    }

    while let Ok(event) = handle.events.try_recv() {
        let _ = enqueue_notification(&mut out_queue, &event);
    }

    flush_writer(out_tx, out_queue, writer_handle, writer_closed).await?;
    Ok(ExitCode::SUCCESS)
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

#[derive(Debug)]
struct RpcParseError {
    id: Option<Value>,
    code: i32,
    message: String,
}

fn parse_rpc_command(line: &str) -> Result<(Option<Value>, Command), RpcParseError> {
    let req: RpcRequest = serde_json::from_str(line).map_err(|err| RpcParseError {
        id: None,
        code: -32700,
        message: format!("parse error: {err}"),
    })?;
    let id = req.id;

    let cmd = if req.method == "command" {
        serde_json::from_value::<Command>(req.params).map_err(|err| RpcParseError {
            id: id.clone(),
            code: -32602,
            message: format!("invalid command params: {err}"),
        })?
    } else {
        let mut obj = match req.params {
            Value::Null => Map::new(),
            Value::Object(map) => map,
            _ => {
                return Err(RpcParseError {
                    id,
                    code: -32602,
                    message: "method params must be a JSON object or null".to_owned(),
                });
            }
        };
        obj.insert("type".to_owned(), Value::String(req.method));
        serde_json::from_value::<Command>(Value::Object(obj)).map_err(|err| RpcParseError {
            id: id.clone(),
            code: -32601,
            message: format!("unknown/invalid method: {err}"),
        })?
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn parses_command_envelope_and_method_shorthand() {
        let (id1, cmd1) = parse_rpc_command(
            r#"{"jsonrpc":"2.0","id":1,"method":"command","params":{"type":"prompt","text":"hi"}}"#,
        )
        .unwrap();
        assert_eq!(id1, Some(Value::from(1)));
        assert_eq!(cmd1, Command::Prompt { text: "hi".into() });

        let (id2, cmd2) =
            parse_rpc_command(r#"{"jsonrpc":"2.0","id":"a","method":"cancel"}"#).unwrap();
        assert_eq!(id2, Some(Value::from("a")));
        assert_eq!(cmd2, Command::Cancel);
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
            // 故意先在读取命令前发满事件通道，再消费命令并持续回发事件，模拟双向满载。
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
        stdin_writer.flush().await.unwrap();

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
        drop(stdin_writer);
        assert_eq!(serve_res, ExitCode::SUCCESS);

        let received = actor.await.unwrap();
        assert_eq!(received, 12);

        let out = read_out.await.unwrap();
        assert!(out.contains("pre-15"));
        assert!(out.contains(r#""id":99"#));
    }
}
