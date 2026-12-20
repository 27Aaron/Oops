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
        yolo: true,
        config,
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
    let _ = handle.next_event().await; // SessionStarted

    // Reject manual compaction before any completed turn exists.
    handle
        .send(Command::Compact { focus: None })
        .await
        .expect("send empty compact");
    assert!(matches!(
        handle.next_event().await,
        Some(Event::CommandRejected { reason }) if reason.contains("nothing to compact")
    ));

    // Complete 3 normal turns.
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

    // Trigger manual compaction with a focus hint.
    handle
        .send(Command::Compact {
            focus: Some("preserve auth invariants".to_string()),
        })
        .await
        .expect("send compact");
    let compacted_summary = match handle.next_event().await {
        Some(Event::ContextCompacted { summary }) => summary,
        other => panic!("expected ContextCompacted, got {other:?}"),
    };
    assert_eq!(
        compacted_summary,
        "SUMMARY: auth invariants preserved; turn 1 settled."
    );

    // Durability & append-only guarantee: earlier journal records are byte-for-byte intact
    // and followed by the durable `context_compacted` entry.
    let raw_after =
        std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    assert!(raw_after.starts_with(&raw_before));
    assert!(raw_after.contains("\"type\":\"context_compacted\""));

    // Run turn 4 after compaction.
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

    // Verify cache-prefix stability and compacted outbound history.
    {
        let seen = p1.seen.lock().expect("lock");
        assert_eq!(seen.len(), 5); // turns 1, 2, 3, compaction, turn 4

        let baseline_system = &seen[0].system_prompt;
        let baseline_tools = &seen[0].tools;
        for req in seen.iter() {
            assert_eq!(&req.system_prompt, baseline_system);
            assert_eq!(&req.tools, baseline_tools);
        }

        // Compaction request includes turn 1 and the focus hint.
        let compact_req = &seen[3];
        assert!(compact_req.messages.iter().any(|m| matches!(
            m,
            Message::User { content } if content == "turn 1 goal"
        )));
        assert!(compact_req.messages.last().is_some_and(|m| matches!(
            m,
            Message::User { content } if content.contains("preserve auth invariants")
        )));

        // Turn 4 receives [compacted summary] + preserved turns 2 & 3 + turn 4 (no verbatim turn 1).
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

    // Resume from disk: visual SessionHistory keeps ALL turns + compaction divider,
    // while outbound LLM messages on turn 5 keep only post-compaction context.
    let p2 = Arc::new(ScriptedProvider {
        seen: Mutex::new(Vec::new()),
    });
    let mut resume_cfg = test_config(ws.path(), sessions.path(), None);
    resume_cfg.resume_session = Some(session_id);
    let mut resumed =
        AgentRuntime::start_session_with_provider(resume_cfg, Arc::clone(&p2) as Arc<dyn Provider>)
            .await
            .expect("resume");

    let _ = resumed.next_event().await; // SessionStarted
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
    let _ = handle.next_event().await; // SessionStarted

    // Turn 1: 60 tokens (< 100) -> no compaction.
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

    // Turn 2: 120 tokens (>= 100) -> completes Turn 2 cleanly, then auto-compacts!
    handle
        .send(Command::SubmitPrompt {
            prompt: "second prompt".to_string(),
        })
        .await
        .expect("send turn 2");
    let mut saw_completed = false;
    let mut saw_compacted = false;
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::TurnCompleted { .. } => saw_completed = true,
            Event::ContextCompacted { summary } => {
                assert_eq!(summary, "AUTO SUMMARY");
                saw_compacted = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_completed && saw_compacted);

    // Mid-compaction cancellation aborts cleanly without appending another ContextCompacted.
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
    provider.compaction_started.notified().await;
    handle
        .send(Command::CancelTurn)
        .await
        .expect("cancel compact");
    assert!(matches!(
        handle.next_event().await,
        Some(Event::CommandRejected { reason }) if reason.contains("cancelled")
    ));

    let journal_len_after_cancel =
        std::fs::read_to_string(journal_path(sessions.path(), &session_id))
            .expect("journal")
            .lines()
            .count();
    assert_eq!(journal_len_before_cancel, journal_len_after_cancel);

    handle.shutdown().await.expect("shutdown");

    // Verify auto-compacted summary replaced Turn 1 while preserving Turn 2.
    let seen = provider.seen.lock().expect("lock");
    // Call 0: turn 1, Call 1: turn 2, Call 2: auto-compaction, Call 3: cancelled manual compact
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
