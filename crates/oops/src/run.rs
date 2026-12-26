use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;

use oops_agent::{LlmProvider, SessionConfig, SessionHandle, spawn_session};
use oops_proto::{ApprovalDecision, Command, Event, StopReason};
use tokio::sync::mpsc;

use crate::interactive::{CtrlCListener, SHUTDOWN_SEND_TIMEOUT};
use crate::render::OutputRenderer;

pub(crate) async fn run_once(
    provider: Arc<dyn LlmProvider>,
    config: SessionConfig,
    prompt: String,
    json_mode: bool,
) -> Result<ExitCode, String> {
    let handle = spawn_session(provider, config);
    let mut ctrl_c = CtrlCListener::spawn();
    let res = run_once_on_handle(
        handle,
        prompt,
        json_mode,
        &mut ctrl_c.rx,
        |renderer, event| {
            let mut stdout = io::stdout().lock();
            let mut stderr = io::stderr().lock();
            renderer.render(event, &mut stdout, &mut stderr)
        },
        |msg| {
            let _ = writeln!(io::stderr(), "{msg}");
        },
    )
    .await;
    ctrl_c.shutdown().await;
    res
}

pub(crate) async fn run_once_on_handle<FRender, FErr>(
    mut handle: SessionHandle,
    prompt: String,
    json_mode: bool,
    ctrl_c_rx: &mut mpsc::Receiver<()>,
    mut render_event: FRender,
    mut write_err: FErr,
) -> Result<ExitCode, String>
where
    FRender: FnMut(&mut OutputRenderer, &Event) -> io::Result<bool>,
    FErr: FnMut(&str),
{
    if handle
        .commands
        .send(Command::Prompt { text: prompt })
        .await
        .is_err()
    {
        write_err("error: session actor terminated unexpectedly");
        handle.wait_quiescent(SHUTDOWN_SEND_TIMEOUT).await;
        return Ok(ExitCode::FAILURE);
    }

    let mut renderer = OutputRenderer::new(json_mode);
    let mut exit_code = ExitCode::SUCCESS;
    let mut cancel_requested = false;
    let mut actor_closed = false;
    let mut render_err: Option<String> = None;

    loop {
        tokio::select! {
            maybe_event = handle.events.recv() => {
                let Some(event) = maybe_event else {
                    write_err("error: session actor terminated unexpectedly");
                    exit_code = ExitCode::FAILURE;
                    actor_closed = true;
                    break;
                };
                let terminal = match render_event(&mut renderer, &event) {
                    Ok(done) => done,
                    Err(err) => {
                        render_err = Some(err.to_string());
                        break;
                    }
                };
                match &event {
                    Event::ApprovalRequired { tool_use_id, .. } => {
                        if handle
                            .commands
                            .send(Command::ApproveTool {
                                tool_use_id: tool_use_id.clone(),
                                decision: ApprovalDecision::Deny {
                                    reason: Some(
                                        "non-interactive run; pass --yolo or --permission-mode auto-edit"
                                            .into(),
                                    ),
                                },
                            })
                            .await
                            .is_err()
                        {
                            write_err("error: session actor terminated unexpectedly");
                            exit_code = ExitCode::FAILURE;
                            actor_closed = true;
                            break;
                        }
                    }
                    Event::Error { .. } => exit_code = ExitCode::FAILURE,
                    Event::TurnCompleted {
                        stop_reason: StopReason::Cancelled,
                        ..
                    } => exit_code = ExitCode::from(130),
                    Event::TurnCompleted {
                        stop_reason: StopReason::MaxTurns,
                        ..
                    } => exit_code = ExitCode::FAILURE,
                    _ => {}
                }
                if terminal {
                    break;
                }
            }
            Some(()) = ctrl_c_rx.recv() => {
                if !cancel_requested {
                    cancel_requested = true;
                    write_err("\n[cancelling... press Ctrl-C again to force quit]");
                    let _ = handle.commands.try_send(Command::Cancel);
                } else {
                    exit_code = ExitCode::from(130);
                    break;
                }
            }
        }
    }

    // 任意退出路径（含第二次 Ctrl-C 与 stdout BrokenPipe）均需排空并等待子进程组静默回收。
    if actor_closed {
        handle.wait_quiescent(SHUTDOWN_SEND_TIMEOUT).await;
    } else {
        handle.shutdown_with_timeout(SHUTDOWN_SEND_TIMEOUT).await;
    }
    if let Some(err) = render_err {
        return Err(err);
    }
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use oops_proto::{PermissionMode, TokenUsage, TurnId};

    use super::*;
    use crate::test_support::{
        TestDir, make_session_config, spawn_mock_provider, sse_text_body, sse_tool_call_body,
    };

    #[tokio::test]
    async fn run_once_end_to_end_with_mock_provider_plain_and_json() {
        let dir = TestDir::new("run_once");
        let ws = dir.workspace();
        let provider = spawn_mock_provider(vec![
            sse_text_body("hello from mock"),
            sse_text_body("json reply"),
        ])
        .await;

        let handle1 = spawn_session(
            Arc::clone(&provider),
            make_session_config(ws.clone(), PermissionMode::Default),
        );
        let (_tx1, mut rx1) = mpsc::channel(4);
        let mut out1 = Vec::new();
        let mut err1 = Vec::new();
        let mut errs1 = Vec::new();
        let code1 = run_once_on_handle(
            handle1,
            "say hi".into(),
            false,
            &mut rx1,
            |renderer, ev| renderer.render(ev, &mut out1, &mut err1),
            |m| errs1.push(m.to_owned()),
        )
        .await
        .unwrap();
        assert_eq!(code1, ExitCode::SUCCESS);
        assert_eq!(String::from_utf8(out1).unwrap(), "hello from mock\n");
        assert!(String::from_utf8(err1).unwrap().contains("in=12 out=4"));
        assert!(errs1.is_empty());

        let handle2 = spawn_session(provider, make_session_config(ws, PermissionMode::Default));
        let (_tx2, mut rx2) = mpsc::channel(4);
        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        let code2 = run_once_on_handle(
            handle2,
            "say json".into(),
            true,
            &mut rx2,
            |renderer, ev| renderer.render(ev, &mut out2, &mut err2),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(code2, ExitCode::SUCCESS);
        let ndjson = String::from_utf8(out2).unwrap();
        assert!(ndjson.contains(r#""type":"text_delta""#));
        assert!(ndjson.contains("json reply"));
        assert!(ndjson.contains(r#""type":"turn_completed""#));
    }

    #[tokio::test]
    async fn run_once_denies_bash_approval_in_non_interactive_mode() {
        let dir = TestDir::new("run_once_deny");
        let ws = dir.workspace();
        let provider = spawn_mock_provider(vec![
            sse_tool_call_body("call-1", "bash", r#"{"command":"echo hi"}"#),
            sse_text_body("understood, denied"),
        ])
        .await;

        let handle = spawn_session(provider, make_session_config(ws, PermissionMode::Default));
        let (_tx, mut rx) = mpsc::channel(4);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_once_on_handle(
            handle,
            "run bash".into(),
            false,
            &mut rx,
            |renderer, ev| renderer.render(ev, &mut out, &mut err),
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(String::from_utf8(out).unwrap(), "understood, denied\n");
        let err_str = String::from_utf8(err).unwrap();
        assert!(err_str.contains("[approval required] bash"));
        assert!(err_str.contains("[tool err] bash"));
    }

    #[tokio::test]
    async fn run_once_double_ctrl_c_and_actor_drop_and_warning() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let (_ev_tx, ev_rx) = mpsc::channel(8);
        let handle = SessionHandle::from_channels(cmd_tx, ev_rx);
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
        let errs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let errs_clone = Arc::clone(&errs);

        let task = tokio::spawn(async move {
            run_once_on_handle(
                handle,
                "stuck".into(),
                false,
                &mut ctrl_rx,
                |_, _| Ok(false),
                move |m| errs_clone.lock().unwrap().push(m.to_owned()),
            )
            .await
        });

        assert_eq!(
            cmd_rx.recv().await,
            Some(Command::Prompt {
                text: "stuck".into()
            })
        );
        ctrl_tx.send(()).await.unwrap();
        assert_eq!(cmd_rx.recv().await, Some(Command::Cancel));
        ctrl_tx.send(()).await.unwrap();
        assert_eq!(cmd_rx.recv().await, Some(Command::Shutdown));
        assert_eq!(task.await.unwrap().unwrap(), ExitCode::from(130));
        assert!(
            errs.lock()
                .unwrap()
                .iter()
                .any(|m| m.contains("press Ctrl-C again"))
        );

        let (cmd_tx2, _cmd_rx2) = mpsc::channel(8);
        let (ev_tx2, ev_rx2) = mpsc::channel(8);
        let handle2 = SessionHandle::from_channels(cmd_tx2, ev_rx2);
        drop(ev_tx2);
        let (_c2, mut rx2) = mpsc::channel(4);
        let mut errs2 = Vec::new();
        let code2 = run_once_on_handle(
            handle2,
            "hi".into(),
            false,
            &mut rx2,
            |_, _| Ok(false),
            |m| errs2.push(m.to_owned()),
        )
        .await
        .unwrap();
        assert_eq!(code2, ExitCode::FAILURE);
        assert!(errs2.iter().any(|m| m.contains("terminated unexpectedly")));

        let (cmd_tx3, mut cmd_rx3) = mpsc::channel(8);
        let (ev_tx3, ev_rx3) = mpsc::channel(8);
        let handle3 = SessionHandle::from_channels(cmd_tx3, ev_rx3);
        tokio::spawn(async move {
            let _ = cmd_rx3.recv().await;
            let _ = ev_tx3
                .send(Event::Warning {
                    message: "soft warn".into(),
                })
                .await;
            let _ = ev_tx3.send(Event::TextDelta { text: "ok".into() }).await;
            let _ = ev_tx3
                .send(Event::TurnCompleted {
                    turn_id: TurnId::from_seq(1),
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                })
                .await;
        });
        let (_c3, mut rx3) = mpsc::channel(4);
        let mut out3 = Vec::new();
        let mut err3 = Vec::new();
        let code3 = run_once_on_handle(
            handle3,
            "hi".into(),
            false,
            &mut rx3,
            |r, ev| r.render(ev, &mut out3, &mut err3),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(code3, ExitCode::SUCCESS);
        assert_eq!(String::from_utf8(out3).unwrap(), "ok\n");
        assert!(
            String::from_utf8(err3)
                .unwrap()
                .contains("[warning] soft warn")
        );

        let (cmd_tx4, mut cmd_rx4) = mpsc::channel(8);
        let (ev_tx4, ev_rx4) = mpsc::channel(8);
        let handle4 = SessionHandle::from_channels(cmd_tx4, ev_rx4);
        tokio::spawn(async move {
            let _ = cmd_rx4.recv().await;
            let _ = ev_tx4
                .send(Event::TurnCompleted {
                    turn_id: TurnId::from_seq(1),
                    stop_reason: StopReason::MaxTurns,
                    usage: TokenUsage {
                        input_tokens: 5,
                        output_tokens: 2,
                        ..Default::default()
                    },
                })
                .await;
        });
        let (_c4, mut rx4) = mpsc::channel(4);
        let mut out4 = Vec::new();
        let mut err4 = Vec::new();
        let code4 = run_once_on_handle(
            handle4,
            "loop".into(),
            false,
            &mut rx4,
            |r, ev| r.render(ev, &mut out4, &mut err4),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(code4, ExitCode::FAILURE);
        let err4_text = String::from_utf8(err4).unwrap();
        assert!(err4_text.contains("[stopped: max_turns limit reached]"));
        assert!(err4_text.contains("in=5 out=2"));
    }

    #[tokio::test]
    async fn run_once_render_error_still_shuts_down_background_processes() {
        let dir = TestDir::new("run_once_broken_pipe_quiescence");
        let ws = dir.workspace();
        let pid_file = dir.join("bg_pipe.pid");
        let cmd_json = serde_json::json!({
            "command": format!("sleep 30 </dev/null >/dev/null 2>&1 & echo $! > {}; wait", pid_file.display()),
            "background": true
        })
        .to_string();
        let provider = spawn_mock_provider(vec![
            sse_tool_call_body("call-bg", "bash", &cmd_json),
            sse_text_body("streaming text into broken pipe"),
        ])
        .await;

        let handle = spawn_session(provider, make_session_config(ws, PermissionMode::Yolo));
        let (_tx, mut rx) = mpsc::channel(4);
        let pid_file_for_cb = pid_file.clone();
        let res = run_once_on_handle(
            handle,
            "start bg".into(),
            false,
            &mut rx,
            move |_r, ev| {
                if matches!(ev, Event::TextDelta { .. }) {
                    // 等后台子进程确实写完 pid 文件后再注入 BrokenPipe，确保测试验证的是“已存活孙进程被回收”而非启动竞态。
                    for _ in 0..50 {
                        if pid_file_for_cb.exists()
                            && std::fs::read_to_string(&pid_file_for_cb)
                                .ok()
                                .and_then(|s| s.trim().parse::<u32>().ok())
                                .is_some()
                        {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    Err(io::Error::from(io::ErrorKind::BrokenPipe))
                } else {
                    Ok(false)
                }
            },
            |_| {},
        )
        .await;
        assert!(res.is_err());

        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let alive = tokio::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(
            !alive,
            "background pid {pid} leaked when stdout broke mid-run"
        );
    }
}
