use std::path::Path;
use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event, HistoryItem, JournalEntry, JournalPayload, SessionId};
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture};
use crate::{AgentError, AgentRuntime, SessionConfig, journal_path};

struct ScriptedProvider {
    chunks: Vec<Result<String, String>>,
    seen_requests: Mutex<Vec<CompletionRequest>>,
}

impl ScriptedProvider {
    fn ok(chunks: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            chunks: chunks.iter().map(|s| Ok((*s).to_string())).collect(),
            seen_requests: Mutex::new(Vec::new()),
        })
    }

    fn failing_after(chunks: &[&str], err: &str) -> Arc<Self> {
        let mut items: Vec<Result<String, String>> =
            chunks.iter().map(|s| Ok((*s).to_string())).collect();
        items.push(Err(err.to_string()));
        Arc::new(Self {
            chunks: items,
            seen_requests: Mutex::new(Vec::new()),
        })
    }
}

impl Provider for ScriptedProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        self.seen_requests
            .lock()
            .expect("lock requests")
            .push(request);
        let chunks = self.chunks.clone();
        Box::pin(async move {
            for item in chunks {
                if cancel.is_cancelled() {
                    return Err(AgentError::Provider {
                        message: "cancelled".to_string(),
                    });
                }
                match item {
                    Ok(text) => {
                        if tx.send(ProviderEvent::TextDelta(text)).await.is_err() {
                            return Ok(());
                        }
                    }
                    Err(message) => return Err(AgentError::Provider { message }),
                }
            }
            Ok(())
        })
    }
}

struct BlockingProvider {
    started: Arc<Notify>,
    cancelled: Arc<Notify>,
}

impl Provider for BlockingProvider {
    fn stream_completion<'a>(
        &'a self,
        _request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        let started = Arc::clone(&self.started);
        let cancelled = Arc::clone(&self.cancelled);
        Box::pin(async move {
            let _ = tx
                .send(ProviderEvent::TextDelta("partial".to_string()))
                .await;
            started.notify_one();
            cancel.cancelled().await;
            cancelled.notify_one();
            Ok(())
        })
    }
}

fn test_session_config(workspace_root: &Path, sessions_dir: &Path) -> SessionConfig {
    SessionConfig {
        workspace_root: workspace_root.to_path_buf(),
        additional_dirs: Vec::new(),
        yolo: false,
        config: Config::default(),
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions_dir.to_path_buf()),
        resume_session: None,
        global_instructions_path: None,
    }
}

fn read_journal_entries(sessions_dir: &Path, session_id: &SessionId) -> Vec<JournalEntry> {
    let raw = std::fs::read_to_string(journal_path(sessions_dir, session_id))
        .expect("journal file must already exist on disk");
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<JournalEntry>(line).expect("valid journal entry"))
        .collect()
}

#[tokio::test]
async fn start_session_rejects_missing_workspace_root() {
    let dir = TempDir::new().expect("temp dir");
    let missing = dir.path().join("nonexistent-workspace-root");
    let err = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: missing.clone(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(dir.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        ScriptedProvider::ok(&[]),
    )
    .await
    .err()
    .expect("missing directory should fail");

    assert!(matches!(
        err,
        AgentError::InvalidWorkspaceRoot { path } if path == missing
    ));
}

#[tokio::test]
async fn session_enforces_durability_ordering_and_resumes_across_restarts() {
    let ws = TempDir::new().expect("ws");
    let dir = TempDir::new().expect("temp dir");
    let provider1 = ScriptedProvider::ok(&["Hello", ", ", "Oops!"]);
    let mut handle = AgentRuntime::start_session_with_provider(
        test_session_config(ws.path(), dir.path()),
        provider1.clone(),
    )
    .await
    .expect("start session");

    let session_id = handle.session_id().clone();
    assert_eq!(
        handle.next_event().await,
        Some(Event::SessionStarted {
            session_id: session_id.clone(),
        })
    );

    let entries = read_journal_entries(dir.path(), &session_id);
    assert_eq!(entries.len(), 1);
    assert!(entries[0].parent_id.is_none());

    handle
        .send(Command::SubmitPrompt {
            prompt: "first".to_string(),
        })
        .await
        .expect("send first");

    let turn1 = match handle.next_event().await {
        Some(Event::TurnStarted { turn_id }) => turn_id,
        other => panic!("expected TurnStarted, got {other:?}"),
    };

    let entries = read_journal_entries(dir.path(), &session_id);
    assert!(entries.len() >= 2);
    assert_eq!(entries[1].parent_id.as_ref(), Some(&entries[0].id));

    let mut collected = String::new();
    loop {
        match handle.next_event().await {
            Some(Event::TextDelta { turn_id, delta }) => {
                assert_eq!(turn_id, turn1);
                collected.push_str(&delta);
            }
            Some(Event::TurnCompleted {
                turn_id,
                auto_compacting,
            }) => {
                assert_eq!(turn_id, turn1);
                assert!(!auto_compacting);
                break;
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert_eq!(collected, "Hello, Oops!");

    let entries = read_journal_entries(dir.path(), &session_id);
    assert_eq!(entries.len(), 4);
    assert!(matches!(
        &entries[3].payload,
        JournalPayload::TurnCompleted { turn_id, .. } if turn_id == &turn1
    ));

    handle.shutdown().await.expect("first shutdown");
    handle.shutdown().await.expect("idempotent second shutdown");
    assert!(matches!(
        handle.send(Command::CancelTurn).await,
        Err(AgentError::SessionClosed)
    ));

    let provider2 = ScriptedProvider::ok(&["Resumed!"]);
    let mut resume_cfg = test_session_config(ws.path(), dir.path());
    resume_cfg.resume_session = Some(session_id.clone());

    let mut resumed = AgentRuntime::start_session_with_provider(resume_cfg, provider2.clone())
        .await
        .expect("resume session");

    assert_eq!(
        resumed.next_event().await,
        Some(Event::SessionStarted {
            session_id: session_id.clone(),
        })
    );
    assert_eq!(
        resumed.next_event().await,
        Some(Event::SessionHistory {
            items: vec![
                HistoryItem::User {
                    content: "first".to_string(),
                },
                HistoryItem::Assistant {
                    content: "Hello, Oops!".to_string(),
                },
            ],
        })
    );

    resumed
        .send(Command::SubmitPrompt {
            prompt: "second".to_string(),
        })
        .await
        .expect("send second");

    while let Some(ev) = resumed.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    let requests = provider2.seen_requests.lock().expect("lock").clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages.len(), 3);
    assert_eq!(
        requests[0].messages[0],
        Message::User {
            content: "first".to_string()
        }
    );
    assert_eq!(
        requests[0].messages[1],
        Message::Assistant {
            content: "Hello, Oops!".to_string(),
            thinking_blocks: Vec::new(),
            tool_calls: Vec::new()
        }
    );
    assert_eq!(
        requests[0].messages[2],
        Message::User {
            content: "second".to_string()
        }
    );

    let all_entries = read_journal_entries(dir.path(), &session_id);
    assert_eq!(all_entries.len(), 7);
    for pair in all_entries.windows(2) {
        assert_eq!(pair[1].parent_id.as_ref(), Some(&pair[0].id));
    }

    resumed.shutdown().await.expect("resumed shutdown");
}

#[tokio::test]
async fn provider_error_journals_turn_failed_and_does_not_pollute_resumed_history() {
    let ws = TempDir::new().expect("ws");
    let dir = TempDir::new().expect("temp dir");
    let provider = ScriptedProvider::failing_after(&["hi"], "upstream closed");
    let mut handle = AgentRuntime::start_session_with_provider(
        test_session_config(ws.path(), dir.path()),
        provider,
    )
    .await
    .expect("start session");

    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "ping".to_string(),
        })
        .await
        .expect("send");

    let turn_id = match handle.next_event().await {
        Some(Event::TurnStarted { turn_id }) => turn_id,
        other => panic!("expected TurnStarted, got {other:?}"),
    };

    assert_eq!(
        handle.next_event().await,
        Some(Event::TextDelta {
            turn_id: turn_id.clone(),
            delta: "hi".to_string(),
        })
    );

    match handle.next_event().await {
        Some(Event::TurnFailed {
            turn_id: failed_id,
            reason,
        }) => {
            assert_eq!(failed_id, turn_id);
            assert!(reason.contains("upstream closed"));
        }
        other => panic!("expected TurnFailed, got {other:?}"),
    }

    let entries = read_journal_entries(dir.path(), &session_id);
    assert!(matches!(
        entries.last().map(|e| &e.payload),
        Some(JournalPayload::TurnFailed { turn_id: id, .. }) if id == &turn_id
    ));

    handle.shutdown().await.expect("shutdown");

    let ok_provider = ScriptedProvider::ok(&["fresh"]);
    let mut resume_cfg = test_session_config(ws.path(), dir.path());
    resume_cfg.resume_session = Some(session_id);

    let mut resumed = AgentRuntime::start_session_with_provider(resume_cfg, ok_provider.clone())
        .await
        .expect("resume session");
    let _ = resumed.next_event().await;
    resumed
        .send(Command::SubmitPrompt {
            prompt: "retry".to_string(),
        })
        .await
        .expect("send retry");
    while let Some(ev) = resumed.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    let requests = ok_provider.seen_requests.lock().expect("lock").clone();
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(
        requests[0].messages[0],
        Message::User {
            content: "retry".to_string()
        }
    );

    resumed.shutdown().await.expect("shutdown resumed");
}

#[tokio::test]
async fn cancel_turn_aborts_in_flight_provider_and_journals_turn_failed() {
    let ws = TempDir::new().expect("ws");
    let dir = TempDir::new().expect("temp dir");
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let provider = Arc::new(BlockingProvider {
        started: Arc::clone(&started),
        cancelled: Arc::clone(&cancelled),
    });

    let mut handle = AgentRuntime::start_session_with_provider(
        test_session_config(ws.path(), dir.path()),
        provider,
    )
    .await
    .expect("start session");

    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "slow".to_string(),
        })
        .await
        .expect("send");

    let turn_id = match handle.next_event().await {
        Some(Event::TurnStarted { turn_id }) => turn_id,
        other => panic!("expected TurnStarted, got {other:?}"),
    };

    assert_eq!(
        handle.next_event().await,
        Some(Event::TextDelta {
            turn_id: turn_id.clone(),
            delta: "partial".to_string(),
        })
    );
    started.notified().await;

    handle.send(Command::CancelTurn).await.expect("cancel turn");
    cancelled.notified().await;

    assert_eq!(
        handle.next_event().await,
        Some(Event::TurnFailed {
            turn_id: turn_id.clone(),
            reason: "turn cancelled".to_string(),
        })
    );

    let entries = read_journal_entries(dir.path(), &session_id);
    assert!(matches!(
        entries.last().map(|e| &e.payload),
        Some(JournalPayload::TurnFailed { turn_id: id, reason })
            if id == &turn_id && reason == "turn cancelled"
    ));

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn resume_rejects_missing_and_corrupted_journals_without_discarding_data() {
    let ws = TempDir::new().expect("ws");
    let dir = TempDir::new().expect("temp dir");
    let missing_id = SessionId::parse("sess-missing").expect("valid id");
    let mut missing_cfg = test_session_config(ws.path(), dir.path());
    missing_cfg.resume_session = Some(missing_id.clone());

    let err = AgentRuntime::start_session_with_provider(missing_cfg, ScriptedProvider::ok(&[]))
        .await
        .err()
        .expect("missing session must fail");
    assert!(matches!(
        err,
        AgentError::SessionNotFound { session_id } if session_id == missing_id
    ));

    let corrupt_id = SessionId::parse("sess-corrupt").expect("valid id");
    let corrupt_path = journal_path(dir.path(), &corrupt_id);
    let original_bytes = "{\"id\":\"e1\",\"parent_id\":null,\"payload\":{\"type\":\"session_created\",\"session_id\":\"sess-corrupt\",\"model\":\"m\"}}\n{not-json\n";
    std::fs::write(&corrupt_path, original_bytes).expect("write corrupt journal");

    let mut corrupt_cfg = test_session_config(ws.path(), dir.path());
    corrupt_cfg.resume_session = Some(corrupt_id.clone());

    let err = AgentRuntime::start_session_with_provider(corrupt_cfg, ScriptedProvider::ok(&[]))
        .await
        .err()
        .expect("corrupted journal must fail");
    assert!(matches!(
        err,
        AgentError::CorruptedJournal { session_id, line: 2, .. } if session_id == corrupt_id
    ));
    assert_eq!(
        std::fs::read_to_string(&corrupt_path).expect("re-read corrupt journal"),
        original_bytes
    );

    let broken_id = SessionId::parse("sess-broken-parent").expect("valid id");
    let broken_path = journal_path(dir.path(), &broken_id);
    let broken_bytes = concat!(
        "{\"id\":\"e1\",\"parent_id\":null,\"payload\":{\"type\":\"session_created\",\"session_id\":\"sess-broken-parent\",\"model\":\"m\"}}\n",
        "{\"id\":\"e2\",\"parent_id\":\"ghost-parent\",\"payload\":{\"type\":\"turn_completed\",\"turn_id\":\"t1\"}}\n"
    );
    std::fs::write(&broken_path, broken_bytes).expect("write broken parent journal");

    let mut broken_cfg = test_session_config(ws.path(), dir.path());
    broken_cfg.resume_session = Some(broken_id.clone());
    let err = AgentRuntime::start_session_with_provider(broken_cfg, ScriptedProvider::ok(&[]))
        .await
        .err()
        .expect("broken parent_id must fail");
    assert!(matches!(
        err,
        AgentError::CorruptedJournal { session_id, line: 2, .. } if session_id == broken_id
    ));

    let self_ref_id = SessionId::parse("sess-self-ref").expect("valid id");
    let self_ref_path = journal_path(dir.path(), &self_ref_id);
    let self_ref_bytes = concat!(
        "{\"id\":\"e1\",\"parent_id\":null,\"payload\":{\"type\":\"session_created\",\"session_id\":\"sess-self-ref\",\"model\":\"m\"}}\n",
        "{\"id\":\"e2\",\"parent_id\":\"e2\",\"payload\":{\"type\":\"turn_completed\",\"turn_id\":\"t1\"}}\n"
    );
    std::fs::write(&self_ref_path, self_ref_bytes).expect("write self-ref journal");
    let mut self_ref_cfg = test_session_config(ws.path(), dir.path());
    self_ref_cfg.resume_session = Some(self_ref_id.clone());
    let err = AgentRuntime::start_session_with_provider(self_ref_cfg, ScriptedProvider::ok(&[]))
        .await
        .err()
        .expect("self-referential parent_id must fail");
    assert!(matches!(
        err,
        AgentError::CorruptedJournal { session_id, line: 2, .. } if session_id == self_ref_id
    ));

    let dup_root_id = SessionId::parse("sess-dup-root").expect("valid id");
    let dup_root_path = journal_path(dir.path(), &dup_root_id);
    let dup_root_bytes = concat!(
        "{\"id\":\"e1\",\"parent_id\":null,\"payload\":{\"type\":\"session_created\",\"session_id\":\"sess-dup-root\",\"model\":\"m\"}}\n",
        "{\"id\":\"e2\",\"parent_id\":\"e1\",\"payload\":{\"type\":\"session_created\",\"session_id\":\"sess-dup-root\",\"model\":\"m\"}}\n"
    );
    std::fs::write(&dup_root_path, dup_root_bytes).expect("write dup-root journal");
    let mut dup_root_cfg = test_session_config(ws.path(), dir.path());
    dup_root_cfg.resume_session = Some(dup_root_id.clone());
    let err = AgentRuntime::start_session_with_provider(dup_root_cfg, ScriptedProvider::ok(&[]))
        .await
        .err()
        .expect("duplicate session_created must fail");
    assert!(matches!(
        err,
        AgentError::CorruptedJournal { session_id, line: 2, .. } if session_id == dup_root_id
    ));
}

#[tokio::test]
async fn concurrent_prompt_emits_command_rejected_without_disrupting_active_turn() {
    let ws = TempDir::new().expect("ws");
    let dir = TempDir::new().expect("temp dir");
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let provider = Arc::new(BlockingProvider {
        started: Arc::clone(&started),
        cancelled: Arc::clone(&cancelled),
    });

    let mut handle = AgentRuntime::start_session_with_provider(
        test_session_config(ws.path(), dir.path()),
        provider,
    )
    .await
    .expect("start session");
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "first".to_string(),
        })
        .await
        .expect("send first");

    let active_turn_id = match handle.next_event().await {
        Some(Event::TurnStarted { turn_id }) => turn_id,
        other => panic!("expected TurnStarted, got {other:?}"),
    };
    let _ = handle.next_event().await;
    started.notified().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "second".to_string(),
        })
        .await
        .expect("send concurrent");
    assert!(matches!(
        handle.next_event().await,
        Some(Event::CommandRejected { reason }) if reason.contains("already in progress")
    ));

    handle.send(Command::CancelTurn).await.expect("cancel");
    cancelled.notified().await;
    assert_eq!(
        handle.next_event().await,
        Some(Event::TurnFailed {
            turn_id: active_turn_id,
            reason: "turn cancelled".to_string(),
        })
    );

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn tool_result_journal_failure_aborts_turn_without_emitting_tool_completed() {
    use oops_proto::ToolCallId;

    use crate::actor::SessionActor;
    use crate::journal::SessionJournal;
    use crate::llm::ToolCallRequest;
    use crate::permission::PermissionGate;
    use crate::workspace::Workspace;

    struct SingleToolProvider;
    impl Provider for SingleToolProvider {
        fn stream_completion<'a>(
            &'a self,
            _request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            Box::pin(async move {
                let _ = tx
                    .send(ProviderEvent::ToolCall(ToolCallRequest {
                        id: ToolCallId::parse("call-jfail").expect("id"),
                        name: "read".to_string(),
                        arguments_json: r#"{"path":"hello.txt"}"#.to_string(),
                    }))
                    .await;
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(ws.path().join("hello.txt"), "hi\n").expect("write");

    let session_id = SessionId::generate();
    let mut journal = SessionJournal::create(
        sessions.path(),
        &session_id,
        oops_proto::ProviderKind::OpenaiChat,
        "test-model",
        ws.path(),
    )
    .await
    .expect("create journal");
    journal.set_fail_on_tool_result(true);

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
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        system_prompt: Config::default().system_prompt,
        session_context_index: None,
        loaded_instruction_dirs: std::collections::HashSet::new(),
        workspace: Workspace::new(ws.path()).await.expect("workspace"),
        permissions: PermissionGate::new(
            oops_proto::PermissionMode::Bypass,
            &oops_proto::PermissionRules::default(),
        ),
        provider: Arc::new(SingleToolProvider),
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
        session_usage: oops_proto::TokenUsage::default(),
        latest_context_tokens: 0,
        turn_baseline_context_tokens: None,
        cmd_rx,
        event_tx,
        cancel: cancel.clone(),
    };
    let task = tokio::spawn(actor.run());

    let _ = event_rx.recv().await;
    cmd_tx
        .send(Command::SubmitPrompt {
            prompt: "read file".to_string(),
        })
        .await
        .expect("submit");

    let mut saw_tool_completed = false;
    let mut saw_turn_failed = false;
    while let Some(ev) = event_rx.recv().await {
        match ev {
            Event::ToolCallCompleted { .. } => saw_tool_completed = true,
            Event::TurnFailed { reason, .. } => {
                assert!(reason.contains("journal IO error"));
                saw_turn_failed = true;
                break;
            }
            _ => {}
        }
    }
    assert!(
        !saw_tool_completed,
        "must not emit ToolCallCompleted when ToolResult failed to persist"
    );
    assert!(saw_turn_failed);

    cancel.cancel();
    task.await.expect("join actor");

    let (_reopened, replay) = SessionJournal::open_existing(sessions.path(), &session_id)
        .await
        .expect("reopen journal");
    assert!(replay.active_turns.is_empty());
    assert!(replay.transcript.is_empty());
}

#[tokio::test]
async fn session_tracks_latest_step_and_cumulative_token_usage() {
    use oops_proto::TokenUsage;

    struct UsageProvider {
        step: std::sync::atomic::AtomicUsize,
    }

    impl Provider for UsageProvider {
        fn stream_completion<'a>(
            &'a self,
            _request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let idx = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                let usage = if idx == 0 {
                    TokenUsage {
                        input_tokens: 1000,
                        output_tokens: 100,
                        cache_read_tokens: 0,
                        cache_write_tokens: 800,
                    }
                } else {
                    TokenUsage {
                        input_tokens: 1500,
                        output_tokens: 50,
                        cache_read_tokens: 1000,
                        cache_write_tokens: 0,
                    }
                };
                let _ = tx
                    .send(ProviderEvent::TextDelta(format!("reply-{idx}")))
                    .await;
                let _ = tx.send(ProviderEvent::Usage(usage)).await;
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let mut handle = AgentRuntime::start_session_with_provider(
        test_session_config(ws.path(), sessions.path()),
        Arc::new(UsageProvider {
            step: std::sync::atomic::AtomicUsize::new(0),
        }),
    )
    .await
    .expect("start");
    let _ = handle.next_event().await;

    let mut usage_events = Vec::new();
    for prompt in ["turn 1", "turn 2"] {
        handle
            .send(Command::SubmitPrompt {
                prompt: prompt.to_string(),
            })
            .await
            .expect("send");
        while let Some(ev) = handle.next_event().await {
            match ev {
                Event::UsageUpdated {
                    step_usage,
                    session_usage,
                    ..
                } => usage_events.push((step_usage, session_usage)),
                Event::TurnCompleted { .. } => break,
                Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
                _ => {}
            }
        }
    }
    handle.shutdown().await.expect("shutdown");

    assert_eq!(usage_events.len(), 2);
    assert_eq!(usage_events[0].0.context_tokens(), 1100);
    assert_eq!(usage_events[1].0.context_tokens(), 1550);
    assert_eq!(
        usage_events[1].1,
        TokenUsage {
            input_tokens: 2500,
            output_tokens: 150,
            cache_read_tokens: 1000,
            cache_write_tokens: 800,
        }
    );
}

#[tokio::test]
async fn session_persists_and_replays_signed_thinking_blocks_across_resume() {
    struct ThinkingProvider {
        seen: Mutex<Vec<CompletionRequest>>,
    }

    impl Provider for ThinkingProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            self.seen.lock().expect("lock").push(request);
            Box::pin(async move {
                let _ = tx
                    .send(ProviderEvent::ThinkingDelta("deep reasoning".to_string()))
                    .await;
                let _ = tx
                    .send(ProviderEvent::ThinkingBlock(
                        oops_proto::ThinkingBlock::Thinking {
                            text: "deep reasoning".to_string(),
                            signature: Some("sig-xyz".to_string()),
                        },
                    ))
                    .await;
                let _ = tx
                    .send(ProviderEvent::ThinkingBlock(
                        oops_proto::ThinkingBlock::Redacted {
                            data: "enc-1".to_string(),
                        },
                    ))
                    .await;
                let _ = tx.send(ProviderEvent::TextDelta("final".to_string())).await;
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let p1 = Arc::new(ThinkingProvider {
        seen: Mutex::new(Vec::new()),
    });
    let mut s1 = AgentRuntime::start_session_with_provider(
        test_session_config(ws.path(), sessions.path()),
        Arc::clone(&p1) as Arc<dyn Provider>,
    )
    .await
    .expect("start");
    let session_id = s1.session_id().clone();
    let _ = s1.next_event().await;

    s1.send(Command::SubmitPrompt {
        prompt: "think about this".to_string(),
    })
    .await
    .expect("send");

    let mut streamed_thinking = String::new();
    while let Some(ev) = s1.next_event().await {
        match ev {
            Event::ThinkingDelta { delta, .. } => streamed_thinking.push_str(&delta),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    s1.shutdown().await.expect("shutdown");
    assert_eq!(streamed_thinking, "deep reasoning");

    let p2 = Arc::new(ThinkingProvider {
        seen: Mutex::new(Vec::new()),
    });
    let mut cfg = test_session_config(ws.path(), sessions.path());
    cfg.resume_session = Some(session_id);
    let mut s2 =
        AgentRuntime::start_session_with_provider(cfg, Arc::clone(&p2) as Arc<dyn Provider>)
            .await
            .expect("resume");
    let _ = s2.next_event().await;
    let Some(Event::SessionHistory { items }) = s2.next_event().await else {
        panic!("expected SessionHistory");
    };
    assert!(matches!(
        &items[1],
        HistoryItem::Thinking { content } if content == "deep reasoning"
    ));

    s2.send(Command::SubmitPrompt {
        prompt: "next".to_string(),
    })
    .await
    .expect("send next");
    while let Some(ev) = s2.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    s2.shutdown().await.expect("shutdown s2");

    let reqs = p2.seen.lock().expect("lock");
    assert_eq!(
        reqs[0].messages[1],
        Message::Assistant {
            content: "final".to_string(),
            thinking_blocks: vec![
                oops_proto::ThinkingBlock::Thinking {
                    text: "deep reasoning".to_string(),
                    signature: Some("sig-xyz".to_string()),
                },
                oops_proto::ThinkingBlock::Redacted {
                    data: "enc-1".to_string(),
                },
            ],
            tool_calls: Vec::new(),
        }
    );
}
