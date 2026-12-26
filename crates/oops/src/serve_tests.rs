use oops_proto::{ApprovalPreview, StopReason, TokenUsage, ToolCallId, TurnId};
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

    let (id2, cmd2) = parse_rpc_command(r#"{"jsonrpc":"2.0","id":"a","method":"cancel"}"#).unwrap();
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

    let (id5, cmd5) = parse_rpc_command(r#"{"jsonrpc":"2.0","id":5,"method":"drain"}"#).unwrap();
    assert_eq!(id5, RpcId::Value(Value::from(5)));
    assert_eq!(cmd5, Command::Drain);
}

#[test]
fn distinguishes_jsonrpc_error_codes_and_preserves_id() {
    let err_parse = parse_rpc_command("{not json").unwrap_err();
    assert_eq!(err_parse.code, -32700);
    assert_eq!(err_parse.response_id(), Some(Value::Null));

    let err_non_obj = parse_rpc_command("[1,2,3]").unwrap_err();
    assert_eq!(err_non_obj.code, -32600);
    assert_eq!(err_non_obj.response_id(), Some(Value::Null));

    let err_ver = parse_rpc_command(r#"{"jsonrpc":"1.0","id":7,"method":"cancel"}"#).unwrap_err();
    assert_eq!(err_ver.code, -32600);
    assert_eq!(err_ver.response_id(), Some(Value::from(7)));

    let err_bad_id =
        parse_rpc_command(r#"{"jsonrpc":"2.0","id":true,"method":"cancel"}"#).unwrap_err();
    assert_eq!(err_bad_id.code, -32600);
    assert_eq!(err_bad_id.response_id(), Some(Value::Null));

    let err_missing_method = parse_rpc_command(r#"{"jsonrpc":"2.0","id":"x"}"#).unwrap_err();
    assert_eq!(err_missing_method.code, -32600);
    assert_eq!(err_missing_method.response_id(), Some(Value::from("x")));

    let err_extra_top =
        parse_rpc_command(r#"{"jsonrpc":"2.0","id":11,"method":"compact","param":{}}"#)
            .unwrap_err();
    assert_eq!(err_extra_top.code, -32600);
    assert_eq!(err_extra_top.response_id(), Some(Value::from(11)));

    let err_shorthand_type = parse_rpc_command(
        r#"{"jsonrpc":"2.0","id":12,"method":"cancel","params":{"type":"shutdown"}}"#,
    )
    .unwrap_err();
    assert_eq!(err_shorthand_type.code, -32602);
    assert_eq!(err_shorthand_type.response_id(), Some(Value::from(12)));

    let err_unknown_param =
        parse_rpc_command(r#"{"jsonrpc":"2.0","id":13,"method":"cancel","params":{"bogus":1}}"#)
            .unwrap_err();
    assert_eq!(err_unknown_param.code, -32602);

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
    let handle = SessionHandle::from_channels(cmd_tx, event_rx);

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

    stdin_writer.write_all(b"\xff\xfe\n").await.unwrap();
    let huge = vec![b'a'; MAX_STDIN_LINE_BYTES + 16];
    stdin_writer.write_all(&huge).await.unwrap();
    stdin_writer.write_all(b"\n").await.unwrap();
    stdin_writer
        .write_all(br#"{"jsonrpc":"2.0","method":"cancel"}"#)
        .await
        .unwrap();
    stdin_writer.write_all(b"\n").await.unwrap();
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
    let handle = SessionHandle::from_channels(cmd_tx, event_rx);

    let (mut stdin_writer, stdin_reader) = tokio::io::duplex(64 * 1024);
    let (stdout_writer, mut stdout_reader) = tokio::io::duplex(64 * 1024);

    let actor = tokio::spawn(async move {
        let cmd = cmd_rx.recv().await.unwrap();
        assert_eq!(cmd, Command::Prompt { text: "hi".into() });
        let drain = cmd_rx.recv().await.unwrap();
        assert_eq!(drain, Command::Drain);
        event_tx
            .send(Event::TurnStarted {
                turn_id: TurnId::from_seq(1),
            })
            .await
            .unwrap();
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
                turn_id: TurnId::from_seq(1),
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            })
            .await
            .unwrap();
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
async fn stdin_eof_after_pending_approval_auto_denies_without_deadlock() {
    let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
    let (event_tx, event_rx) = mpsc::channel(8);
    let handle = SessionHandle::from_channels(cmd_tx, event_rx);

    let (mut stdin_writer, stdin_reader) = tokio::io::duplex(64 * 1024);
    let (stdout_writer, stdout_reader) = tokio::io::duplex(64 * 1024);
    let (approval_seen_tx, approval_seen_rx) = tokio::sync::oneshot::channel();

    let actor = tokio::spawn(async move {
        assert_eq!(
            cmd_rx.recv().await.unwrap(),
            Command::Prompt {
                text: "run bash".into()
            }
        );
        event_tx
            .send(Event::ApprovalRequired {
                tool_use_id: ToolCallId::parse("c1").unwrap(),
                tool_name: "bash".into(),
                preview: ApprovalPreview::Generic {
                    summary: "ls".into(),
                },
            })
            .await
            .unwrap();
        while let Some(cmd) = cmd_rx.recv().await {
            if let Command::ApproveTool {
                tool_use_id,
                decision: ApprovalDecision::Deny { .. },
            } = cmd
            {
                assert_eq!(tool_use_id, ToolCallId::parse("c1").unwrap());
                event_tx
                    .send(Event::TurnCompleted {
                        turn_id: TurnId::from_seq(1),
                        stop_reason: StopReason::EndTurn,
                        usage: TokenUsage::default(),
                    })
                    .await
                    .unwrap();
                break;
            }
        }
    });

    let read_out = tokio::spawn(async move {
        let mut approval_seen_tx = Some(approval_seen_tx);
        let mut reader = BufReader::new(stdout_reader);
        let mut all = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await.unwrap();
            if n == 0 {
                break;
            }
            if line.contains("approval_required")
                && let Some(tx) = approval_seen_tx.take()
            {
                let _ = tx.send(());
            }
            all.push_str(&line);
        }
        all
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
        .write_all(br#"{"jsonrpc":"2.0","id":1,"method":"prompt","params":{"text":"run bash"}}"#)
        .await
        .unwrap();
    stdin_writer.write_all(b"\n").await.unwrap();
    // 等 serve 在 stdin 尚未关闭时先收到 ApprovalRequired，再关闭 stdin 复现死锁。
    approval_seen_rx.await.unwrap();
    stdin_writer.shutdown().await.unwrap();

    let exit = tokio::time::timeout(Duration::from_secs(2), serve_task)
        .await
        .expect("serve deadlocked on pending approval + stdin EOF")
        .unwrap()
        .unwrap();
    assert_eq!(exit, ExitCode::SUCCESS);
    actor.await.unwrap();
    let out = read_out.await.unwrap();
    assert!(out.contains("turn_completed"));
}

#[tokio::test]
async fn broken_stdout_pipe_sends_shutdown_without_stalling_five_seconds() {
    let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
    let (event_tx, event_rx) = mpsc::channel(8);
    let handle = SessionHandle::from_channels(cmd_tx, event_rx);

    let (_stdin_writer, stdin_reader) = tokio::io::duplex(64);
    let (stdout_writer, stdout_reader) = tokio::io::duplex(64);
    drop(stdout_reader);

    let actor = tokio::spawn(async move {
        let _ = event_tx
            .send(Event::TextDelta {
                text: "trigger broken pipe".into(),
            })
            .await;
        cmd_rx.recv().await
    });

    let started = tokio::time::Instant::now();
    let _ = run_serve_with_io(
        handle,
        BufReader::new(stdin_reader),
        stdout_writer,
        std::future::pending::<()>(),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "broken stdout pipe stalled for {:?}",
        started.elapsed()
    );
    assert_eq!(actor.await.unwrap(), Some(Command::Shutdown));
}

#[tokio::test]
async fn unexpected_actor_close_returns_failure_exit_code() {
    let (cmd_tx, _cmd_rx) = mpsc::channel(8);
    let (event_tx, event_rx) = mpsc::channel(8);
    let handle = SessionHandle::from_channels(cmd_tx, event_rx);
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
    let handle = SessionHandle::from_channels(cmd_tx, event_rx);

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
