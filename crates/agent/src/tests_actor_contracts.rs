use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use oops_proto::{Command, Config, Event, ToolCallId};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Provider, ProviderEvent, ProviderFuture, ToolCallRequest};
use crate::{AgentRuntime, CliOverrides, SessionConfig, journal_path};

#[tokio::test]
async fn max_tool_steps_fails_before_executing_or_approving_step_32_tools() {
    struct StepCapProvider {
        step: AtomicUsize,
        emit_tools_on_step_32: bool,
    }

    impl Provider for StepCapProvider {
        fn stream_completion<'a>(
            &'a self,
            _request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let current = self.step.fetch_add(1, Ordering::SeqCst) + 1;
            let emit_tools_on_step_32 = self.emit_tools_on_step_32;
            Box::pin(async move {
                if current < 32 {
                    let _ = tx
                        .send(ProviderEvent::ToolCall(ToolCallRequest {
                            id: ToolCallId::parse(format!("call-read-{current}")).expect("id"),
                            name: "read".to_string(),
                            arguments_json: r#"{"path":"seed.txt"}"#.to_string(),
                        }))
                        .await;
                } else if emit_tools_on_step_32 {
                    let _ = tx
                        .send(ProviderEvent::ToolCall(ToolCallRequest {
                            id: ToolCallId::parse("call-write-32").expect("id"),
                            name: "write".to_string(),
                            arguments_json: r#"{"path":"step32.txt","content":"must not exist"}"#
                                .to_string(),
                        }))
                        .await;
                    let _ = tx
                        .send(ProviderEvent::ToolCall(ToolCallRequest {
                            id: ToolCallId::parse("call-bash-32").expect("id"),
                            name: "bash".to_string(),
                            arguments_json: r#"{"command":"touch bash32.txt"}"#.to_string(),
                        }))
                        .await;
                } else {
                    let _ = tx
                        .send(ProviderEvent::TextDelta("done at step 32".to_string()))
                        .await;
                }
                Ok(())
            })
        }
    }

    // 1. With yolo=true, step 32 tool calls must fail immediately without executing write or bash.
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(ws.path().join("seed.txt"), "seed\n").expect("write seed");

    let mut yolo_handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            yolo: true,
            config: Config::default(),
            cli_overrides: CliOverrides::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::new(StepCapProvider {
            step: AtomicUsize::new(0),
            emit_tools_on_step_32: true,
        }),
    )
    .await
    .expect("start yolo session");
    let yolo_id = yolo_handle.session_id().clone();
    let _ = yolo_handle.next_event().await;

    yolo_handle
        .send(Command::SubmitPrompt {
            prompt: "loop forever".to_string(),
        })
        .await
        .expect("send");

    let mut completed_tools = 0usize;
    let mut failed_reason = None;
    while let Some(ev) = yolo_handle.next_event().await {
        match ev {
            Event::ToolCallStarted { tool_call_id, .. } => {
                assert_ne!(tool_call_id.as_str(), "call-write-32");
                assert_ne!(tool_call_id.as_str(), "call-bash-32");
            }
            Event::ToolCallCompleted { tool_call_id, .. } => {
                assert_ne!(tool_call_id.as_str(), "call-write-32");
                assert_ne!(tool_call_id.as_str(), "call-bash-32");
                completed_tools += 1;
            }
            Event::TurnFailed { reason, .. } => {
                failed_reason = Some(reason);
                break;
            }
            Event::TurnCompleted { .. } => panic!("step 32 with tools must fail"),
            _ => {}
        }
    }
    yolo_handle.shutdown().await.expect("shutdown yolo");

    assert_eq!(completed_tools, 31);
    assert!(
        failed_reason
            .as_deref()
            .is_some_and(|r| r.contains("exceeded maximum tool steps per turn (32)"))
    );
    assert!(!ws.path().join("step32.txt").exists());
    assert!(!ws.path().join("bash32.txt").exists());
    let raw_journal =
        std::fs::read_to_string(journal_path(sessions.path(), &yolo_id)).expect("journal");
    assert!(!raw_journal.contains("call-write-32\",\"tool_name\":\"write\",\"ok\""));
    assert!(!raw_journal.contains("call-bash-32\",\"tool_name\":\"bash\",\"ok\""));

    // 2. With yolo=false, step 32 gated tools fail without prompting for approval.
    let mut gated_handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            yolo: false,
            config: Config::default(),
            cli_overrides: CliOverrides::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::new(StepCapProvider {
            step: AtomicUsize::new(0),
            emit_tools_on_step_32: true,
        }),
    )
    .await
    .expect("start gated session");
    let _ = gated_handle.next_event().await;
    gated_handle
        .send(Command::SubmitPrompt {
            prompt: "loop gated".to_string(),
        })
        .await
        .expect("send");

    let mut saw_failed = false;
    while let Some(ev) = gated_handle.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                panic!("step 32 must fail before requesting approval: {request:?}");
            }
            Event::TurnFailed { reason, .. } => {
                assert!(reason.contains("exceeded maximum tool steps per turn (32)"));
                saw_failed = true;
                break;
            }
            Event::TurnCompleted { .. } => panic!("expected TurnFailed"),
            _ => {}
        }
    }
    assert!(saw_failed);
    gated_handle.shutdown().await.expect("shutdown gated");

    // 3. Exact boundary: 31 tool steps followed by a final text answer on step 32 succeeds.
    let mut ok_handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            yolo: false,
            config: Config::default(),
            cli_overrides: CliOverrides::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::new(StepCapProvider {
            step: AtomicUsize::new(0),
            emit_tools_on_step_32: false,
        }),
    )
    .await
    .expect("start boundary session");
    let _ = ok_handle.next_event().await;
    ok_handle
        .send(Command::SubmitPrompt {
            prompt: "finish at 32".to_string(),
        })
        .await
        .expect("send");

    let mut text = String::new();
    let mut saw_completed = false;
    while let Some(ev) = ok_handle.next_event().await {
        match ev {
            Event::TextDelta { delta, .. } => text.push_str(&delta),
            Event::TurnCompleted { .. } => {
                saw_completed = true;
                break;
            }
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    assert!(saw_completed);
    assert_eq!(text, "done at step 32");
    ok_handle.shutdown().await.expect("shutdown ok");
}

#[tokio::test]
async fn failed_and_cancelled_turns_restore_latest_context_tokens_preventing_spurious_auto_compact()
{
    use oops_proto::{ConfigLayer, TokenUsage};
    use tokio::sync::Notify;

    struct UsageRollbackProvider {
        call: AtomicUsize,
        cancel_turn_started: Arc<Notify>,
    }

    impl Provider for UsageRollbackProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let is_compaction = request.messages.last().is_some_and(|m| match m {
                crate::llm::Message::User { content } => {
                    content.contains("Compact the conversation history")
                }
                _ => false,
            });
            let idx = self.call.fetch_add(1, Ordering::SeqCst);
            let cancel_started = Arc::clone(&self.cancel_turn_started);
            Box::pin(async move {
                if is_compaction {
                    let _ = tx
                        .send(ProviderEvent::TextDelta("REAL AUTO SUMMARY".to_string()))
                        .await;
                    return Ok(());
                }
                match idx {
                    // Turn 1: succeeds below threshold (60 < 100).
                    0 => {
                        let _ = tx
                            .send(ProviderEvent::Usage(TokenUsage {
                                input_tokens: 40,
                                output_tokens: 20,
                                ..TokenUsage::default()
                            }))
                            .await;
                        let _ = tx.send(ProviderEvent::TextDelta("t1".to_string())).await;
                        Ok(())
                    }
                    // Turn 2: exceeds threshold (150 >= 100), then fails with provider error.
                    1 => {
                        let _ = tx
                            .send(ProviderEvent::Usage(TokenUsage {
                                input_tokens: 100,
                                output_tokens: 50,
                                ..TokenUsage::default()
                            }))
                            .await;
                        Err(crate::AgentError::Provider {
                            message: "mid-turn error".to_string(),
                        })
                    }
                    // Turn 3: completes without emitting Usage; must NOT inherit Turn 2's 150 tokens.
                    2 => {
                        let _ = tx.send(ProviderEvent::TextDelta("t3".to_string())).await;
                        Ok(())
                    }
                    // Turn 4: exceeds threshold (160 >= 100), then gets cancelled mid-stream.
                    3 => {
                        let _ = tx
                            .send(ProviderEvent::Usage(TokenUsage {
                                input_tokens: 110,
                                output_tokens: 50,
                                ..TokenUsage::default()
                            }))
                            .await;
                        cancel_started.notify_one();
                        cancel.cancelled().await;
                        Ok(())
                    }
                    // Turn 5: completes without Usage; must NOT inherit Turn 4's 160 tokens.
                    4 => {
                        let _ = tx.send(ProviderEvent::TextDelta("t5".to_string())).await;
                        Ok(())
                    }
                    // Turn 6: genuinely exceeds threshold (120 >= 100) and completes -> triggers auto-compact.
                    _ => {
                        let _ = tx
                            .send(ProviderEvent::Usage(TokenUsage {
                                input_tokens: 90,
                                output_tokens: 30,
                                ..TokenUsage::default()
                            }))
                            .await;
                        let _ = tx.send(ProviderEvent::TextDelta("t6".to_string())).await;
                        Ok(())
                    }
                }
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let cancel_started = Arc::new(Notify::new());
    let cfg = Config::resolve([ConfigLayer {
        auto_compact_tokens: Some(100),
        ..ConfigLayer::default()
    }])
    .expect("resolve config");

    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            yolo: true,
            config: cfg,
            cli_overrides: CliOverrides::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::new(UsageRollbackProvider {
            call: AtomicUsize::new(0),
            cancel_turn_started: Arc::clone(&cancel_started),
        }),
    )
    .await
    .expect("start");
    let _ = handle.next_event().await;

    // Turn 1 succeeds below threshold.
    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 1".to_string(),
        })
        .await
        .expect("send t1");
    while let Some(ev) = handle.next_event().await {
        if let Event::TurnCompleted {
            auto_compacting, ..
        } = ev
        {
            assert!(!auto_compacting);
            break;
        }
    }

    // Turn 2 emits 150 tokens then fails.
    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 2 fail".to_string(),
        })
        .await
        .expect("send t2");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnFailed { .. }) {
            break;
        }
    }

    // Turn 3 emits no Usage; must not spuriously auto-compact.
    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 3 no usage".to_string(),
        })
        .await
        .expect("send t3");
    while let Some(ev) = handle.next_event().await {
        assert!(!matches!(
            ev,
            Event::ContextCompactionStarted { .. } | Event::ContextCompacted { .. }
        ));
        if let Event::TurnCompleted {
            auto_compacting, ..
        } = ev
        {
            assert!(!auto_compacting);
            break;
        }
    }

    // Turn 4 emits 160 tokens then is cancelled.
    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 4 cancel".to_string(),
        })
        .await
        .expect("send t4");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::UsageUpdated { .. }) {
            break;
        }
    }
    cancel_started.notified().await;
    handle.send(Command::CancelTurn).await.expect("cancel t4");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnFailed { .. }) {
            break;
        }
    }

    // Turn 5 emits no Usage; still must not spuriously auto-compact.
    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 5 no usage".to_string(),
        })
        .await
        .expect("send t5");
    while let Some(ev) = handle.next_event().await {
        assert!(!matches!(
            ev,
            Event::ContextCompactionStarted { .. } | Event::ContextCompacted { .. }
        ));
        if let Event::TurnCompleted {
            auto_compacting, ..
        } = ev
        {
            assert!(!auto_compacting);
            break;
        }
    }

    // Turn 6 genuinely hits 120 tokens and completes -> auto-compact triggers normally.
    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 6 trigger".to_string(),
        })
        .await
        .expect("send t6");
    let mut saw_compacted = false;
    while let Some(ev) = handle.next_event().await {
        if let Event::ContextCompacted { summary } = ev {
            assert_eq!(summary, "REAL AUTO SUMMARY");
            saw_compacted = true;
            break;
        }
    }
    assert!(saw_compacted);
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn active_turn_rejects_concurrent_commands_with_command_specific_reasons() {
    use oops_proto::ProviderKind;
    use tokio::sync::Notify;

    struct HoldingProvider {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    impl Provider for HoldingProvider {
        fn stream_completion<'a>(
            &'a self,
            _request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let started = Arc::clone(&self.started);
            let release = Arc::clone(&self.release);
            Box::pin(async move {
                let _ = tx
                    .send(ProviderEvent::TextDelta("working".to_string()))
                    .await;
                started.notify_one();
                tokio::select! {
                    () = cancel.cancelled() => {}
                    () = release.notified() => {}
                }
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            yolo: true,
            config: Config::default(),
            cli_overrides: CliOverrides::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::new(HoldingProvider {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        }),
    )
    .await
    .expect("start");
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "active".to_string(),
        })
        .await
        .expect("submit");
    let active_turn_id = match handle.next_event().await {
        Some(Event::TurnStarted { turn_id }) => turn_id,
        other => panic!("expected TurnStarted, got {other:?}"),
    };
    let _ = handle.next_event().await;
    started.notified().await;

    let cases = [
        (
            Command::SubmitPrompt {
                prompt: "second".to_string(),
            },
            "another turn is already in progress",
        ),
        (
            Command::SwitchModel {
                model: "gpt-5".to_string(),
            },
            "cannot switch model while a turn is in progress",
        ),
        (
            Command::SwitchProvider {
                provider: ProviderKind::Anthropic,
                model: None,
            },
            "cannot switch provider while a turn is in progress",
        ),
        (
            Command::Compact { focus: None },
            "cannot compact context while a turn is in progress",
        ),
    ];

    for (cmd, expected_reason) in cases {
        handle.send(cmd).await.expect("send concurrent command");
        assert_eq!(
            handle.next_event().await,
            Some(Event::CommandRejected {
                reason: expected_reason.to_string(),
            })
        );
    }

    release.notify_one();
    assert_eq!(
        handle.next_event().await,
        Some(Event::TurnCompleted {
            turn_id: active_turn_id,
            auto_compacting: false,
        })
    );
    handle.shutdown().await.expect("shutdown");
}
