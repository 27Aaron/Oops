use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event, HistoryItem, SessionId, TokenUsage, ToolCallId};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::test_config;
use crate::actor::SessionActor;
use crate::journal::SessionJournal;
use crate::llm::{
    CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
};
use crate::permission::PermissionGate;
use crate::workspace::Workspace;
use crate::{AgentError, AgentRuntime, CliOverrides, SessionConfig, journal_path};

#[tokio::test]
async fn compaction_error_empty_summary_and_journal_failure_roll_back_cleanly() {
    enum CompactBehavior {
        Error,
        WhitespaceOnly,
        OkSummary,
    }

    struct RollbackProvider {
        mode: Mutex<CompactBehavior>,
        seen: Mutex<Vec<CompletionRequest>>,
    }

    impl Provider for RollbackProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let is_compaction = request.messages.last().is_some_and(|m| match m {
                Message::User { content } => content.contains("Compact the conversation history"),
                _ => false,
            });
            self.seen.lock().expect("lock").push(request);
            let action = match &*self.mode.lock().expect("lock") {
                CompactBehavior::Error => 0u8,
                CompactBehavior::WhitespaceOnly => 1u8,
                CompactBehavior::OkSummary => 2u8,
            };
            Box::pin(async move {
                if is_compaction {
                    return match action {
                        0 => Err(AgentError::Provider {
                            message: "compact upstream 500".to_string(),
                        }),
                        1 => {
                            let _ = tx
                                .send(ProviderEvent::TextDelta("  \n\t ".to_string()))
                                .await;
                            Ok(())
                        }
                        _ => {
                            let _ = tx
                                .send(ProviderEvent::TextDelta("VALID SUMMARY".to_string()))
                                .await;
                            Ok(())
                        }
                    };
                }
                let _ = tx
                    .send(ProviderEvent::TextDelta("turn ok".to_string()))
                    .await;
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let session_id = SessionId::generate();
    let cfg = Config::default();
    let mut journal = SessionJournal::create(
        sessions.path(),
        &session_id,
        cfg.provider,
        &cfg.model,
        ws.path(),
    )
    .await
    .expect("create journal");
    journal.set_fail_on_context_compacted(true);

    let provider = Arc::new(RollbackProvider {
        mode: Mutex::new(CompactBehavior::Error),
        seen: Mutex::new(Vec::new()),
    });
    let (cmd_tx, cmd_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(16);
    let cancel = CancellationToken::new();

    let actor = SessionActor {
        session_id: session_id.clone(),
        nesting_depth: 0,
        config: SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: cfg.clone(),
            cli_overrides: CliOverrides::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        system_prompt: cfg.system_prompt,
        session_context_index: None,
        loaded_instruction_dirs: std::collections::HashSet::new(),
        workspace: Workspace::new(ws.path()).await.expect("workspace"),
        permissions: PermissionGate::new(
            oops_proto::PermissionMode::Bypass,
            &oops_proto::PermissionRules::default(),
        ),
        provider: Arc::clone(&provider) as Arc<dyn Provider>,
        provider_factory: None,
        journal,
        checkpoints: crate::checkpoint::CheckpointStore::open_sync(sessions.path(), &session_id),
        bg_tasks: crate::bg_tasks::BackgroundTaskManager::new(cancel.clone(), mpsc::channel(4).0),
        bg_done_rx: mpsc::channel(4).1,
        mcp: Arc::new(tokio::sync::Mutex::new(crate::mcp::McpManager::new(
            ws.path().to_path_buf(),
            Default::default(),
        ))),
        mcp_tool_defs: Vec::new(),
        compaction_summary: None,
        active_turns: Vec::new(),
        replayed_items: Vec::new(),
        todo_items: Vec::new(),
        resumed_config_notice: None,
        session_usage: TokenUsage::default(),
        latest_context_tokens: 0,
        turn_baseline_context_tokens: None,
        cmd_rx,
        event_tx,
        cancel: cancel.clone(),
    };
    let task = tokio::spawn(actor.run());
    let _ = event_rx.recv().await;

    for prompt in ["kept turn 1", "kept turn 2", "kept turn 3"] {
        cmd_tx
            .send(Command::SubmitPrompt {
                prompt: prompt.to_string(),
            })
            .await
            .expect("send turn");
        while let Some(ev) = event_rx.recv().await {
            if matches!(ev, Event::TurnCompleted { .. }) {
                break;
            }
        }
    }

    for (mode, expected_err) in [
        (CompactBehavior::Error, "compact upstream 500"),
        (CompactBehavior::WhitespaceOnly, "empty summary"),
        (
            CompactBehavior::OkSummary,
            "failed to persist context compaction",
        ),
    ] {
        *provider.mode.lock().expect("lock") = mode;
        cmd_tx
            .send(Command::Compact { focus: None })
            .await
            .expect("send compact");
        assert_eq!(
            event_rx.recv().await,
            Some(Event::ContextCompactionStarted { auto: false })
        );
        assert!(matches!(
            event_rx.recv().await,
            Some(Event::ContextCompactionFailed { reason, auto: false })
                if reason.contains(expected_err)
        ));
    }

    // All three failed compactions must leave active_turns and compaction_summary untouched.
    cmd_tx
        .send(Command::SubmitPrompt {
            prompt: "turn 4 after rollbacks".to_string(),
        })
        .await
        .expect("send turn 4");
    while let Some(ev) = event_rx.recv().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    cancel.cancel();
    task.await.expect("join actor");

    let raw = std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    assert!(!raw.contains("\"type\":\"context_compacted\""));

    let seen = provider.seen.lock().expect("lock");
    let turn4_msgs = &seen.last().expect("turn 4 request").messages;
    assert!(!turn4_msgs.iter().any(|m| matches!(
        m,
        Message::User { content } if content.contains("[Compacted conversation summary]")
    )));
    for kept in ["kept turn 1", "kept turn 2", "kept turn 3"] {
        assert!(turn4_msgs.iter().any(|m| matches!(
            m,
            Message::User { content } if content == kept
        )));
    }
}

#[tokio::test]
async fn compaction_preserves_paired_tool_calls_and_results_across_live_and_resume() {
    struct ToolTurnProvider {
        seen: Mutex<Vec<CompletionRequest>>,
    }

    impl Provider for ToolTurnProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let last_is_tool = matches!(request.messages.last(), Some(Message::Tool { .. }));
            let last_user = request.messages.last().and_then(|m| match m {
                Message::User { content } => Some(content.clone()),
                _ => None,
            });
            self.seen.lock().expect("lock").push(request);
            Box::pin(async move {
                if let Some(text) = last_user {
                    if text.contains("Compact the conversation history") {
                        let _ = tx
                            .send(ProviderEvent::TextDelta("TOOLS SUMMARY".to_string()))
                            .await;
                    } else if text == "read alpha" {
                        let _ = tx
                            .send(ProviderEvent::ToolCall(ToolCallRequest {
                                id: ToolCallId::parse("call-alpha").expect("id"),
                                name: "read".to_string(),
                                arguments_json: r#"{"path":"alpha.txt"}"#.to_string(),
                            }))
                            .await;
                    } else if text == "read beta" {
                        let _ = tx
                            .send(ProviderEvent::ToolCall(ToolCallRequest {
                                id: ToolCallId::parse("call-beta").expect("id"),
                                name: "read".to_string(),
                                arguments_json: r#"{"path":"beta.txt"}"#.to_string(),
                            }))
                            .await;
                    } else {
                        let _ = tx
                            .send(ProviderEvent::TextDelta(format!("ack: {text}")))
                            .await;
                    }
                } else if last_is_tool {
                    let _ = tx
                        .send(ProviderEvent::TextDelta("tool step done".to_string()))
                        .await;
                }
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(ws.path().join("alpha.txt"), "ALPHA_DATA\n").expect("write alpha");
    std::fs::write(ws.path().join("beta.txt"), "BETA_DATA\n").expect("write beta");

    let p1 = Arc::new(ToolTurnProvider {
        seen: Mutex::new(Vec::new()),
    });
    let mut handle = AgentRuntime::start_session_with_provider(
        test_config(ws.path(), sessions.path(), None),
        Arc::clone(&p1) as Arc<dyn Provider>,
    )
    .await
    .expect("start");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    for prompt in ["read alpha", "read beta", "plain turn 3"] {
        handle
            .send(Command::SubmitPrompt {
                prompt: prompt.to_string(),
            })
            .await
            .expect("send");
        while let Some(ev) = handle.next_event().await {
            if matches!(ev, Event::TurnCompleted { .. }) {
                break;
            }
        }
    }

    handle
        .send(Command::Compact { focus: None })
        .await
        .expect("compact");
    assert_eq!(
        handle.next_event().await,
        Some(Event::ContextCompactionStarted { auto: false })
    );
    assert_eq!(
        handle.next_event().await,
        Some(Event::ContextCompacted {
            summary: "TOOLS SUMMARY".to_string(),
        })
    );

    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 4 live".to_string(),
        })
        .await
        .expect("send turn 4");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");

    let assert_paired_history = |msgs: &[Message]| {
        assert!(matches!(
            &msgs[0],
            Message::User { content } if content.contains("TOOLS SUMMARY")
        ));
        assert!(!msgs.iter().any(|m| match m {
            Message::Assistant { tool_calls, .. } => {
                tool_calls.iter().any(|c| c.id.as_str() == "call-alpha")
            }
            Message::Tool { tool_call_id, .. } => tool_call_id.as_str() == "call-alpha",
            Message::User { .. } => false,
        }));
        let call_pos = msgs
            .iter()
            .position(|m| {
                matches!(
                    m,
                    Message::Assistant { tool_calls, .. }
                        if tool_calls.iter().any(|c| c.id.as_str() == "call-beta")
                )
            })
            .expect("retained turn 2 must include call-beta request");
        assert!(matches!(
            &msgs[call_pos + 1],
            Message::Tool { tool_call_id, ok: true, content }
                if tool_call_id.as_str() == "call-beta" && content.contains("BETA_DATA")
        ));
    };

    {
        let seen = p1.seen.lock().expect("lock");
        let compact_req = &seen[seen.len() - 2];
        assert!(compact_req.messages.iter().any(|m| matches!(
            m,
            Message::Tool { tool_call_id, content, .. }
                if tool_call_id.as_str() == "call-alpha" && content.contains("ALPHA_DATA")
        )));
        assert_paired_history(&seen.last().expect("turn 4").messages);
    }

    let p2 = Arc::new(ToolTurnProvider {
        seen: Mutex::new(Vec::new()),
    });
    let mut resume_cfg = test_config(ws.path(), sessions.path(), None);
    resume_cfg.resume_session = Some(session_id);
    let mut resumed =
        AgentRuntime::start_session_with_provider(resume_cfg, Arc::clone(&p2) as Arc<dyn Provider>)
            .await
            .expect("resume");
    let _ = resumed.next_event().await;
    let Some(Event::SessionHistory { items }) = resumed.next_event().await else {
        panic!("expected SessionHistory");
    };
    assert!(items.iter().any(|i| matches!(
        i,
        HistoryItem::Tool { tool_call_id, .. } if tool_call_id.as_str() == "call-alpha"
    )));
    assert!(items.iter().any(|i| matches!(
        i,
        HistoryItem::Compacted { summary } if summary == "TOOLS SUMMARY"
    )));

    resumed
        .send(Command::SubmitPrompt {
            prompt: "turn 5 resumed".to_string(),
        })
        .await
        .expect("send turn 5");
    while let Some(ev) = resumed.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    resumed.shutdown().await.expect("shutdown resumed");

    let seen2 = p2.seen.lock().expect("lock");
    assert_paired_history(&seen2[0].messages);
}
