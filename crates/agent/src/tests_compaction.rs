mod edge_cases;

use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, ConfigLayer, Event, HistoryItem, ProviderKind, TokenUsage};
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture};
use crate::{AgentRuntime, SessionConfig, journal_path};

fn test_config(
    ws: &std::path::Path,
    sessions: &std::path::Path,
    auto_compact_tokens: Option<u64>,
) -> SessionConfig {
    let config = Config::resolve([ConfigLayer {
        provider: Some(ProviderKind::OpenaiResponses),
        model: Some("gpt-5".to_string()),
        auto_compact_tokens,
        ..ConfigLayer::default()
    }])
    .expect("resolve config");
    SessionConfig {
        workspace_root: ws.to_path_buf(),
        additional_dirs: Vec::new(),
        config: Config {
            permission_mode: oops_proto::PermissionMode::Bypass,
            ..config
        },
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions.to_path_buf()),
        resume_session: None,
        global_instructions_path: None,
    }
}

#[tokio::test]
async fn manual_compact_with_focus_preserves_recent_turns_cache_prefix_and_full_visual_resume() {
    struct ScriptedProvider {
        seen: Mutex<Vec<CompletionRequest>>,
    }

    impl Provider for ScriptedProvider {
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
            let idx = {
                let mut guard = self.seen.lock().expect("lock");
                guard.push(request);
                guard.len()
            };
            Box::pin(async move {
                let text = if is_compaction {
                    "SUMMARY: auth invariants preserved; turn 1 settled.".to_string()
                } else {
                    format!("reply #{idx}")
                };
                let _ = tx.send(ProviderEvent::TextDelta(text)).await;
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let p1 = Arc::new(ScriptedProvider {
        seen: Mutex::new(Vec::new()),
    });

    let mut handle = AgentRuntime::start_session_with_provider(
        test_config(ws.path(), sessions.path(), None),
        Arc::clone(&p1) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    handle
        .send(Command::Compact { focus: None })
        .await
        .expect("send empty compact");
    assert!(matches!(
        handle.next_event().await,
        Some(Event::CommandRejected { reason }) if reason.contains("nothing to compact")
    ));

    for prompt in ["turn 1 goal", "turn 2 details", "turn 3 checks"] {
        handle
            .send(Command::SubmitPrompt {
                prompt: prompt.to_string(),
            })
            .await
            .expect("send prompt");
        while let Some(ev) = handle.next_event().await {
            if matches!(ev, Event::TurnCompleted { .. }) {
                break;
            }
        }
    }

    let raw_before =
        std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");

    handle
        .send(Command::Compact {
            focus: Some("preserve auth invariants".to_string()),
        })
        .await
        .expect("send compact");
    assert_eq!(
        handle.next_event().await,
        Some(Event::ContextCompactionStarted { auto: false })
    );
    let compacted_summary = match handle.next_event().await {
        Some(Event::ContextCompacted { summary }) => summary,
        other => panic!("expected ContextCompacted, got {other:?}"),
    };
    assert_eq!(
        compacted_summary,
        "SUMMARY: auth invariants preserved; turn 1 settled."
    );

    let raw_after =
        std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    assert!(raw_after.starts_with(&raw_before));
    assert!(raw_after.contains("\"type\":\"context_compacted\""));

    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 4 follow-up".to_string(),
        })
        .await
        .expect("send turn 4");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");

    {
        let seen = p1.seen.lock().expect("lock");
        assert_eq!(seen.len(), 5);

        let baseline_system = &seen[0].system_prompt;
        let baseline_tools = &seen[0].tools;
        for req in seen.iter() {
            assert_eq!(&req.system_prompt, baseline_system);
            assert_eq!(&req.tools, baseline_tools);
        }

        let compact_req = &seen[3];
        assert!(compact_req.messages.iter().any(|m| matches!(
            m,
            Message::User { content } if content == "turn 1 goal"
        )));
        assert!(compact_req.messages.last().is_some_and(|m| matches!(
            m,
            Message::User { content } if content.contains("preserve auth invariants")
        )));

        let turn4_msgs = &seen[4].messages;
        assert!(matches!(
            &turn4_msgs[0],
            Message::User { content }
                if content.contains("[Compacted conversation summary]")
                    && content.contains("SUMMARY: auth invariants preserved")
        ));
        assert!(!turn4_msgs.iter().any(|m| matches!(
            m,
            Message::User { content } if content == "turn 1 goal"
        )));
        assert!(turn4_msgs.iter().any(|m| matches!(
            m,
            Message::User { content } if content == "turn 2 details"
        )));
        assert!(turn4_msgs.iter().any(|m| matches!(
            m,
            Message::User { content } if content == "turn 3 checks"
        )));
        assert!(matches!(
            turn4_msgs.last(),
            Some(Message::User { content }) if content == "turn 4 follow-up"
        ));
    }

    let p2 = Arc::new(ScriptedProvider {
        seen: Mutex::new(Vec::new()),
    });
    let mut resume_cfg = test_config(ws.path(), sessions.path(), None);
    resume_cfg.resume_session = Some(session_id);
    let mut resumed =
        AgentRuntime::start_session_with_provider(resume_cfg, Arc::clone(&p2) as Arc<dyn Provider>)
            .await
            .expect("resume");

    let _ = resumed.next_event().await;
    let history_items = match resumed.next_event().await {
        Some(Event::SessionHistory { items }) => items,
        other => panic!("expected SessionHistory, got {other:?}"),
    };
    assert!(history_items.iter().any(|item| matches!(
        item,
        HistoryItem::User { content } if content == "turn 1 goal"
    )));
    assert!(history_items.iter().any(|item| matches!(
        item,
        HistoryItem::Compacted { summary } if summary.contains("SUMMARY: auth invariants preserved")
    )));
    assert!(history_items.iter().any(|item| matches!(
        item,
        HistoryItem::User { content } if content == "turn 4 follow-up"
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
    assert_eq!(seen2.len(), 1);
    let turn5_msgs = &seen2[0].messages;
    assert!(matches!(
        &turn5_msgs[0],
        Message::User { content } if content.contains("SUMMARY: auth invariants preserved")
    ));
    assert!(!turn5_msgs.iter().any(|m| matches!(
        m,
        Message::User { content } if content == "turn 1 goal"
    )));
    assert!(turn5_msgs.iter().any(|m| matches!(
        m,
        Message::User { content } if content == "turn 2 details"
    )));
    assert!(turn5_msgs.iter().any(|m| matches!(
        m,
        Message::User { content } if content == "turn 4 follow-up"
    )));
}

#[tokio::test]
async fn auto_compact_triggers_when_threshold_exceeded_and_cancel_aborts_cleanly() {
    struct AutoCompactProvider {
        seen: Mutex<Vec<CompletionRequest>>,
        call_num: Mutex<usize>,
        block_compaction: Mutex<bool>,
        compaction_started: Notify,
    }

    impl Provider for AutoCompactProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let is_compaction = request.messages.last().is_some_and(|m| match m {
                Message::User { content } => content.contains("Compact the conversation history"),
                _ => false,
            });
            let block = is_compaction && *self.block_compaction.lock().expect("lock");
            let n = {
                self.seen.lock().expect("lock").push(request);
                let mut c = self.call_num.lock().expect("lock");
                *c += 1;
                *c
            };
            Box::pin(async move {
                if block {
                    self.compaction_started.notify_one();
                    cancel.cancelled().await;
                    return Ok(());
                }
                if is_compaction {
                    let _ = tx
                        .send(ProviderEvent::TextDelta("AUTO SUMMARY".to_string()))
                        .await;
                    return Ok(());
                }
                let usage = if n == 1 {
                    TokenUsage {
                        input_tokens: 40,
                        output_tokens: 20,
                        ..TokenUsage::default()
                    }
                } else {
                    TokenUsage {
                        input_tokens: 80,
                        output_tokens: 40,
                        ..TokenUsage::default()
                    }
                };
                let _ = tx.send(ProviderEvent::Usage(usage)).await;
                let _ = tx
                    .send(ProviderEvent::TextDelta(format!("answer {n}")))
                    .await;
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let provider = Arc::new(AutoCompactProvider {
        seen: Mutex::new(Vec::new()),
        call_num: Mutex::new(0),
        block_compaction: Mutex::new(false),
        compaction_started: Notify::new(),
    });

    let mut handle = AgentRuntime::start_session_with_provider(
        test_config(ws.path(), sessions.path(), Some(100)),
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "first prompt".to_string(),
        })
        .await
        .expect("send turn 1");
    while let Some(ev) = handle.next_event().await {
        assert!(!matches!(ev, Event::ContextCompacted { .. }));
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    handle
        .send(Command::SubmitPrompt {
            prompt: "second prompt".to_string(),
        })
        .await
        .expect("send turn 2");
    let mut saw_completed_auto = false;
    let mut saw_started_auto = false;
    let mut saw_compacted = false;
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::TurnCompleted {
                auto_compacting, ..
            } => {
                assert!(auto_compacting);
                saw_completed_auto = true;
            }
            Event::ContextCompactionStarted { auto } => {
                assert!(auto);
                assert!(saw_completed_auto);
                saw_started_auto = true;
            }
            Event::ContextCompacted { summary } => {
                assert!(saw_started_auto);
                assert_eq!(summary, "AUTO SUMMARY");
                saw_compacted = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_completed_auto && saw_started_auto && saw_compacted);

    *provider.block_compaction.lock().expect("lock") = true;
    let journal_len_before_cancel =
        std::fs::read_to_string(journal_path(sessions.path(), &session_id))
            .expect("journal")
            .lines()
            .count();

    handle
        .send(Command::Compact { focus: None })
        .await
        .expect("start blocked compact");
    assert_eq!(
        handle.next_event().await,
        Some(Event::ContextCompactionStarted { auto: false })
    );
    provider.compaction_started.notified().await;
    handle
        .send(Command::CancelTurn)
        .await
        .expect("cancel compact");
    assert!(matches!(
        handle.next_event().await,
        Some(Event::ContextCompactionFailed { reason, auto: false }) if reason.contains("cancelled")
    ));

    let journal_len_after_cancel =
        std::fs::read_to_string(journal_path(sessions.path(), &session_id))
            .expect("journal")
            .lines()
            .count();
    assert_eq!(journal_len_before_cancel, journal_len_after_cancel);

    handle.shutdown().await.expect("shutdown");

    let seen = provider.seen.lock().expect("lock");
    assert_eq!(seen.len(), 4);
    assert!(seen[3].messages.iter().any(|m| matches!(
        m,
        Message::User { content } if content.contains("AUTO SUMMARY")
    )));
    assert!(!seen[3].messages.iter().any(|m| matches!(
        m,
        Message::User { content } if content == "first prompt"
    )));
}

#[tokio::test]
async fn compaction_strips_pre_compaction_thinking_signatures_live_and_on_resume() {
    use oops_proto::ThinkingBlock;

    struct SignedThinkingProvider {
        seen: Mutex<Vec<CompletionRequest>>,
        step: Mutex<usize>,
    }

    impl Provider for SignedThinkingProvider {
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
            let n = {
                self.seen.lock().expect("lock").push(request);
                let mut s = self.step.lock().expect("lock");
                *s += 1;
                *s
            };
            Box::pin(async move {
                if is_compaction {
                    let _ = tx
                        .send(ProviderEvent::TextDelta(
                            "COMPACT SUMMARY FOR ANTHROPIC".to_string(),
                        ))
                        .await;
                    return Ok(());
                }
                let thought = format!("thought #{n}");
                let _ = tx.send(ProviderEvent::ThinkingDelta(thought.clone())).await;
                let _ = tx
                    .send(ProviderEvent::ThinkingBlock(ThinkingBlock::Thinking {
                        text: thought,
                        signature: Some(format!("sig-{n}")),
                    }))
                    .await;
                let _ = tx
                    .send(ProviderEvent::ThinkingBlock(ThinkingBlock::Thinking {
                        text: String::new(),
                        signature: Some(format!("sig-empty-{n}")),
                    }))
                    .await;
                let _ = tx
                    .send(ProviderEvent::ThinkingBlock(ThinkingBlock::Redacted {
                        data: format!("blob-{n}"),
                    }))
                    .await;
                let _ = tx
                    .send(ProviderEvent::TextDelta(format!("reply #{n}")))
                    .await;
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let ant_cfg = Config::resolve([ConfigLayer {
        provider: Some(ProviderKind::Anthropic),
        model: Some("claude-sonnet-4".to_string()),
        ..ConfigLayer::default()
    }])
    .expect("resolve anthropic config");
    let make_session_cfg = |resume| SessionConfig {
        workspace_root: ws.path().to_path_buf(),
        additional_dirs: Vec::new(),
        config: Config {
            permission_mode: oops_proto::PermissionMode::Bypass,
            ..ant_cfg.clone()
        },
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions.path().to_path_buf()),
        resume_session: resume,
        global_instructions_path: None,
    };

    let p1 = Arc::new(SignedThinkingProvider {
        seen: Mutex::new(Vec::new()),
        step: Mutex::new(0),
    });
    let mut handle = AgentRuntime::start_session_with_provider(
        make_session_cfg(None),
        Arc::clone(&p1) as Arc<dyn Provider>,
    )
    .await
    .expect("start");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    for prompt in ["turn 1", "turn 2", "turn 3"] {
        handle
            .send(Command::SubmitPrompt {
                prompt: prompt.to_string(),
            })
            .await
            .expect("send turn");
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
    assert!(matches!(
        handle.next_event().await,
        Some(Event::ContextCompacted { .. })
    ));

    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 4 after compact".to_string(),
        })
        .await
        .expect("send turn 4");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");

    {
        let seen = p1.seen.lock().expect("lock");
        assert_eq!(seen.len(), 5);
        // Retained pre-compaction turns (2 & 3) in live turn 4 request must have signatures & redacted blocks stripped.
        let turn4_assistants: Vec<&Vec<ThinkingBlock>> = seen[4]
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::Assistant {
                    thinking_blocks, ..
                } => Some(thinking_blocks),
                _ => None,
            })
            .collect();
        assert_eq!(turn4_assistants.len(), 2);
        assert_eq!(
            turn4_assistants[0],
            &vec![ThinkingBlock::Thinking {
                text: "thought #2".to_string(),
                signature: None,
            }]
        );
        assert_eq!(
            turn4_assistants[1],
            &vec![ThinkingBlock::Thinking {
                text: "thought #3".to_string(),
                signature: None,
            }]
        );
    }

    let p2 = Arc::new(SignedThinkingProvider {
        seen: Mutex::new(Vec::new()),
        step: Mutex::new(10),
    });
    let mut resumed = AgentRuntime::start_session_with_provider(
        make_session_cfg(Some(session_id)),
        Arc::clone(&p2) as Arc<dyn Provider>,
    )
    .await
    .expect("resume");
    let _ = resumed.next_event().await;
    let Some(Event::SessionHistory { items }) = resumed.next_event().await else {
        panic!("expected SessionHistory");
    };
    assert!(items.iter().any(|item| matches!(
        item,
        HistoryItem::Thinking { content } if content == "thought #2"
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
    assert_eq!(seen2.len(), 1);
    let turn5_assistants: Vec<&Vec<ThinkingBlock>> = seen2[0]
        .messages
        .iter()
        .filter_map(|m| match m {
            Message::Assistant {
                thinking_blocks, ..
            } => Some(thinking_blocks),
            _ => None,
        })
        .collect();
    assert_eq!(turn5_assistants.len(), 3);
    // Retained pre-compaction turns remain stripped on resume.
    assert_eq!(
        turn5_assistants[0],
        &vec![ThinkingBlock::Thinking {
            text: "thought #2".to_string(),
            signature: None,
        }]
    );
    assert_eq!(
        turn5_assistants[1],
        &vec![ThinkingBlock::Thinking {
            text: "thought #3".to_string(),
            signature: None,
        }]
    );
    // Post-compaction turn 4 (step #5) keeps its valid signatures and redacted block.
    assert_eq!(
        turn5_assistants[2],
        &vec![
            ThinkingBlock::Thinking {
                text: "thought #5".to_string(),
                signature: Some("sig-5".to_string()),
            },
            ThinkingBlock::Thinking {
                text: String::new(),
                signature: Some("sig-empty-5".to_string()),
            },
            ThinkingBlock::Redacted {
                data: "blob-5".to_string(),
            },
        ]
    );
}

#[tokio::test]
async fn auto_compaction_failure_emits_compaction_failed_not_command_rejected() {
    struct FailAutoCompactProvider;

    impl Provider for FailAutoCompactProvider {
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
            Box::pin(async move {
                if is_compaction {
                    return Err(crate::AgentError::Provider {
                        message: "compaction upstream 503".to_string(),
                    });
                }
                let _ = tx
                    .send(ProviderEvent::Usage(TokenUsage {
                        input_tokens: 150,
                        output_tokens: 50,
                        ..TokenUsage::default()
                    }))
                    .await;
                let _ = tx
                    .send(ProviderEvent::TextDelta("turn reply".to_string()))
                    .await;
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let mut handle = AgentRuntime::start_session_with_provider(
        test_config(ws.path(), sessions.path(), Some(100)),
        Arc::new(FailAutoCompactProvider),
    )
    .await
    .expect("start");
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "trigger auto compact".to_string(),
        })
        .await
        .expect("send");

    let mut saw_completed_auto = false;
    let mut saw_started_auto = false;
    let mut saw_failed_auto = false;
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::CommandRejected { reason } => {
                panic!("auto-compaction failure must not emit CommandRejected: {reason}");
            }
            Event::TurnCompleted {
                auto_compacting, ..
            } => {
                assert!(auto_compacting);
                saw_completed_auto = true;
            }
            Event::ContextCompactionStarted { auto } => {
                assert!(auto);
                assert!(saw_completed_auto);
                saw_started_auto = true;
            }
            Event::ContextCompactionFailed { reason, auto } => {
                assert!(auto);
                assert!(saw_started_auto);
                assert!(reason.contains("compaction upstream 503"));
                saw_failed_auto = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_completed_auto && saw_started_auto && saw_failed_auto);
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn compaction_prefers_configured_fast_model_over_primary_model() {
    struct FastModelCompactProvider {
        seen: Mutex<Vec<CompletionRequest>>,
    }

    impl Provider for FastModelCompactProvider {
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
            Box::pin(async move {
                let text = if is_compaction {
                    "FAST MODEL SUMMARY".to_string()
                } else {
                    "turn reply".to_string()
                };
                let _ = tx.send(ProviderEvent::TextDelta(text)).await;
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let provider = Arc::new(FastModelCompactProvider {
        seen: Mutex::new(Vec::new()),
    });
    let cfg = Config::resolve([ConfigLayer {
        model: Some("main-heavy-model".to_string()),
        fast_model: Some("fast-mini-model".to_string()),
        ..ConfigLayer::default()
    }])
    .expect("resolve config");

    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            config: Config {
                permission_mode: oops_proto::PermissionMode::Bypass,
                ..cfg
            },
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start");
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 1".to_string(),
        })
        .await
        .expect("submit");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    handle
        .send(Command::Compact { focus: None })
        .await
        .expect("compact");
    while let Some(ev) = handle.next_event().await {
        if let Event::ContextCompacted { summary } = ev {
            assert_eq!(summary, "FAST MODEL SUMMARY");
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");

    let seen = provider.seen.lock().expect("lock");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].model, "main-heavy-model");
    assert_eq!(seen[1].model, "fast-mini-model");
}
