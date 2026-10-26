use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::sync::Arc;

use oops_agent::{LlmProvider, SessionConfig, spawn_session};
use oops_proto::{Command, Event};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::mpsc;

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

/// 通过 stdio 暴露换行分隔的 JSON-RPC 2.0 协议，供未来桌面端或外部宿主复用引擎。
pub async fn run_serve(
    provider: Arc<dyn LlmProvider>,
    config: SessionConfig,
) -> Result<ExitCode, String> {
    let mut handle = spawn_session(provider, config);
    let mut lines_rx = spawn_stdin_lines();
    let mut stdout = io::stdout().lock();

    loop {
        tokio::select! {
            maybe_event = handle.events.recv() => {
                match maybe_event {
                    Some(event) => {
                        write_notification(&mut stdout, &event).map_err(|e| e.to_string())?;
                    }
                    None => break,
                }
            }
            maybe_line = lines_rx.recv() => {
                let Some(line) = maybe_line else {
                    let _ = handle.commands.send(Command::Shutdown).await;
                    break;
                };
                if line.trim().is_empty() {
                    continue;
                }
                match parse_rpc_command(&line) {
                    Ok((id, cmd)) => {
                        let is_shutdown = matches!(cmd, Command::Shutdown);
                        if handle.commands.send(cmd).await.is_err() {
                            if let Some(id) = id {
                                write_error(&mut stdout, id, -32000, "session actor closed")
                                    .map_err(|e| e.to_string())?;
                            }
                            break;
                        }
                        if let Some(id) = id {
                            write_ok(&mut stdout, id).map_err(|e| e.to_string())?;
                        }
                        if is_shutdown {
                            break;
                        }
                    }
                    Err(err) => {
                        write_error(
                            &mut stdout,
                            err.id.unwrap_or(Value::Null),
                            err.code,
                            &err.message,
                        )
                        .map_err(|e| e.to_string())?;
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                let _ = handle.commands.send(Command::Shutdown).await;
                break;
            }
        }
    }

    while let Ok(event) = handle.events.try_recv() {
        let _ = write_notification(&mut stdout, &event);
    }
    Ok(ExitCode::SUCCESS)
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

fn write_ok(out: &mut impl Write, id: Value) -> io::Result<()> {
    let resp = RpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(serde_json::json!({ "accepted": true })),
        error: None,
    };
    write_json_line(out, &resp)
}

fn write_error(out: &mut impl Write, id: Value, code: i32, message: &str) -> io::Result<()> {
    let resp = RpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(RpcError {
            code,
            message: message.to_owned(),
        }),
    };
    write_json_line(out, &resp)
}

fn write_notification(out: &mut impl Write, event: &Event) -> io::Result<()> {
    let notif = RpcNotification {
        jsonrpc: "2.0",
        method: "event",
        params: event,
    };
    write_json_line(out, &notif)
}

fn write_json_line<T: Serialize>(out: &mut impl Write, value: &T) -> io::Result<()> {
    let line = serde_json::to_string(value).map_err(io::Error::other)?;
    writeln!(out, "{line}")?;
    out.flush()
}

fn spawn_stdin_lines() -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel(32);
    std::thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(text) => {
                    if tx.blocking_send(text).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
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
        let mut buf = Vec::new();
        write_notification(
            &mut buf,
            &Event::TextDelta {
                text: "hello".into(),
            },
        )
        .unwrap();
        let line = String::from_utf8(buf).unwrap();
        assert!(line.contains(r#""jsonrpc":"2.0""#));
        assert!(line.contains(r#""method":"event""#));
        assert!(line.contains(r#""type":"text_delta""#));
    }
}
