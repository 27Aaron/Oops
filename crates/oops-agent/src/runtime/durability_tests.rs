use super::*;

struct LargeOutputTool;

impl Tool for LargeOutputTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "big_out".into(),
            description: "returns large tool output".into(),
            input_schema_json: r#"{"type":"object"}"#.into(),
        }
    }

    fn execute<'a>(
        &'a self,
        _input_json: &'a str,
        _ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        Box::pin(async move { Ok(ToolOutput::ok("x".repeat(400))) })
    }
}

#[tokio::test]
async fn auto_compaction_triggers_mid_tool_loop_and_manual_compact_is_cancelable() {
    let (_dir, ws) = temp_ws("m9_mid_loop_and_cancel");

    let provider = Arc::new(ScriptedProvider::new(vec![
        (0, tool_resp(vec![("c1", "big_out", "{}")])),
        (0, text_resp("mid-loop summary")),
        (0, text_resp("final answer after compact")),
    ]));
    let mut handle = spawn_session(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        SessionConfig {
            workspace: ws.clone(),
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 5,
            context_window: 120,
            keep_recent_tokens: 10,
            thinking: None,
            tools: ToolRegistry::new(vec![Arc::new(LargeOutputTool)]),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::in_memory(vec![
                Message::user_text("old turn"),
                Message::assistant(vec![ContentBlock::Text {
                    text: "old reply".into(),
                }]),
            ]),
        },
    );

    handle
        .commands
        .send(Command::Prompt {
            text: "trigger big tool".into(),
        })
        .await
        .unwrap();

    let mut saw_compacted = false;
    while let Some(ev) = handle.events.recv().await {
        match ev {
            Event::Compacted { summary, .. } => {
                assert_eq!(summary, "mid-loop summary");
                saw_compacted = true;
            }
            Event::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                ..
            } => break,
            _ => {}
        }
    }
    assert!(
        saw_compacted,
        "expected auto-compaction to trigger before step 2 in tool loop"
    );
    {
        let reqs = provider.seen_requests.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(matches!(
            &reqs[2][0].content[0],
            ContentBlock::Text { text } if text.contains("mid-loop summary")
        ));
        assert_strict_alternation_and_paired_tools(&reqs[2]);
    }
    handle.commands.send(Command::Shutdown).await.unwrap();

    let provider2 = Arc::new(ScriptedProvider::new(vec![
        (5_000, text_resp("slow summary")),
        (5_000, text_resp("slow summary 2")),
    ]));
    let mut handle2 = spawn_session(
        provider2,
        SessionConfig {
            workspace: ws,
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 3,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: 8,
            thinking: None,
            tools: ToolRegistry::default(),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::in_memory(vec![
                Message::user_text("u1"),
                Message::assistant(vec![ContentBlock::Text { text: "a1".into() }]),
                Message::user_text("u2"),
                Message::assistant(vec![ContentBlock::Text { text: "a2".into() }]),
            ]),
        },
    );

    handle2.commands.send(Command::Compact).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    handle2.commands.send(Command::Cancel).await.unwrap();
    let ev = tokio::time::timeout(Duration::from_secs(2), handle2.events.recv())
        .await
        .expect("compact cancel should not hang")
        .unwrap();
    assert!(matches!(
        ev,
        Event::Error {
            code: ErrorCode::Cancelled,
            message,
            retryable: false,
        } if message.contains("cancelled")
    ));

    handle2.commands.send(Command::Compact).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    handle2.commands.send(Command::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while handle2.events.recv().await.is_some() {}
    })
    .await
    .expect("compact shutdown should exit promptly");
}

struct CleanupSignalProvider {
    cleaned: Arc<std::sync::atomic::AtomicBool>,
}

impl LlmProvider for CleanupSignalProvider {
    fn stream_completion<'a>(
        &'a self,
        _request: &'a CompletionRequest,
        _events: &'a mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<CompletionResponse, OopsError>> {
        let cleaned = Arc::clone(&self.cleaned);
        Box::pin(async move {
            cancel.cancelled().await;
            tokio::time::sleep(Duration::from_millis(30)).await;
            cleaned.store(true, std::sync::atomic::Ordering::SeqCst);
            Err(OopsError::Cancelled)
        })
    }
}

#[tokio::test]
async fn session_handle_shutdown_waits_for_actor_task_completion() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (_dir, ws) = temp_ws("l11_shutdown");

    let idle_handle = spawn_session(
        Arc::new(ScriptedProvider::new(Vec::new())),
        SessionConfig {
            workspace: ws.clone(),
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 2,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: ToolRegistry::default(),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::default(),
        },
    );
    tokio::time::timeout(Duration::from_secs(2), idle_handle.shutdown())
        .await
        .expect("idle shutdown should complete promptly");

    let cleaned = Arc::new(AtomicBool::new(false));
    let mut active_handle = spawn_session(
        Arc::new(CleanupSignalProvider {
            cleaned: Arc::clone(&cleaned),
        }),
        SessionConfig {
            workspace: ws,
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 2,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: ToolRegistry::default(),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::default(),
        },
    );
    active_handle
        .commands
        .send(Command::Prompt {
            text: "wait".into(),
        })
        .await
        .unwrap();
    assert!(matches!(
        active_handle.events.recv().await,
        Some(Event::TurnStarted { .. })
    ));
    tokio::time::timeout(Duration::from_secs(2), active_handle.shutdown())
        .await
        .expect("active shutdown should finish cleanly");
    assert!(
        cleaned.load(Ordering::SeqCst),
        "shutdown must await actor task completion"
    );
}

#[tokio::test]
async fn drain_completes_active_turn_queued_follow_ups_and_compaction_before_exit() {
    let (_dir, ws) = temp_ws("drain_graceful");

    let provider = Arc::new(ScriptedProvider::new(vec![
        (50, text_resp("first")),
        (20, text_resp("second")),
    ]));
    let mut handle = spawn_session(
        provider,
        SessionConfig {
            workspace: ws.clone(),
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 4,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: ToolRegistry::default(),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::default(),
        },
    );
    handle
        .commands
        .send(Command::Prompt { text: "one".into() })
        .await
        .unwrap();
    handle
        .commands
        .send(Command::FollowUp { text: "two".into() })
        .await
        .unwrap();
    handle.commands.send(Command::Drain).await.unwrap();

    let mut completed_reasons = Vec::new();
    while let Some(ev) = handle.events.recv().await {
        if let Event::TurnCompleted { stop_reason, .. } = ev {
            completed_reasons.push(stop_reason);
        }
    }
    assert_eq!(
        completed_reasons,
        vec![StopReason::EndTurn, StopReason::EndTurn]
    );
    handle.wait_quiescent(Duration::from_secs(2)).await;

    let provider2 = Arc::new(ScriptedProvider::new(vec![(50, text_resp("drained sum"))]));
    let mut handle2 = spawn_session(
        provider2,
        SessionConfig {
            workspace: ws,
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 2,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: 8,
            thinking: None,
            tools: ToolRegistry::default(),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::in_memory(vec![
                Message::user_text("u1"),
                Message::assistant(vec![ContentBlock::Text { text: "a1".into() }]),
                Message::user_text("u2"),
                Message::assistant(vec![ContentBlock::Text { text: "a2".into() }]),
            ]),
        },
    );
    handle2.commands.send(Command::Compact).await.unwrap();
    handle2.commands.send(Command::Drain).await.unwrap();

    let mut saw_compacted = false;
    while let Some(ev) = handle2.events.recv().await {
        if let Event::Compacted { summary, .. } = ev {
            assert_eq!(summary, "drained sum");
            saw_compacted = true;
        }
    }
    assert!(saw_compacted, "Drain must not abort active Compact");
    handle2.wait_quiescent(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn dropping_events_mid_tool_and_resuming_crashed_session_preserve_strict_alternation() {
    let (dir, ws) = temp_ws("closed_events_durability");
    let store = SessionStore::new(dir.join("sessions"));
    let timeline = store.create(&ws, "test-model").unwrap();
    let session_id = timeline.session_id().unwrap().clone();

    let provider = Arc::new(ScriptedProvider::new(vec![(
        0,
        tool_resp(vec![("c1", "bash", r#"{"command":"echo hi"}"#)]),
    )]));
    let mut handle = spawn_session(
        provider,
        SessionConfig {
            workspace: ws.clone(),
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 4,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: default_tools(),
            permission_mode: PermissionMode::Default,
            timeline,
        },
    );

    handle
        .commands
        .send(Command::Prompt {
            text: "run restricted tool".into(),
        })
        .await
        .unwrap();
    // 等待 ApprovalRequired（此时 User + Assistant(ToolUse) 已刷入磁盘），随后模拟前端意外断开丢弃 events。
    while let Some(ev) = handle.events.recv().await {
        if matches!(ev, Event::ApprovalRequired { .. }) {
            break;
        }
    }
    handle.wait_quiescent(Duration::from_secs(2)).await;

    let mut reopened = store.open(&ws, &session_id).unwrap();
    assert_strict_alternation_and_paired_tools(reopened.messages());
    assert_eq!(reopened.messages().last().unwrap().role, Role::Assistant);

    // 再模拟进程 SIGKILL 留下悬空 Assistant(ToolUse)，验证 --resume 后新回合自动修复历史并拒绝空白 Prompt。
    let _ = reopened
        .append_message(Message::user_text("before sigkill"))
        .unwrap();
    let _ = reopened
        .append_message(Message::assistant(vec![ContentBlock::ToolUse {
            id: ToolCallId::parse("crash-1").unwrap(),
            name: "read".into(),
            input_json: r#"{"path":"README.md"}"#.into(),
        }]))
        .unwrap();
    drop(reopened);

    let resumed_timeline = store.open(&ws, &session_id).unwrap();
    let provider2 = Arc::new(ScriptedProvider::new(vec![(0, text_resp("recovered ok"))]));
    let mut handle2 = spawn_session(
        Arc::clone(&provider2) as Arc<dyn LlmProvider>,
        SessionConfig {
            workspace: ws.clone(),
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 4,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: default_tools(),
            permission_mode: PermissionMode::Default,
            timeline: resumed_timeline,
        },
    );

    handle2
        .commands
        .send(Command::Prompt {
            text: "   \t  ".into(),
        })
        .await
        .unwrap();
    handle2
        .commands
        .send(Command::Prompt {
            text: "continue after crash".into(),
        })
        .await
        .unwrap();
    handle2.commands.send(Command::Drain).await.unwrap();

    let mut saw_empty_err = false;
    let mut saw_turn_done = false;
    while let Some(ev) = handle2.events.recv().await {
        match ev {
            Event::Error {
                code: ErrorCode::Config,
                ..
            } => saw_empty_err = true,
            Event::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                ..
            } => saw_turn_done = true,
            _ => {}
        }
    }
    handle2.wait_quiescent(Duration::from_secs(2)).await;
    assert!(saw_empty_err);
    assert!(saw_turn_done);

    let recorded = provider2.seen_requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_strict_alternation_and_paired_tools(&recorded[0]);

    let final_reopened = store.open(&ws, &session_id).unwrap();
    assert_strict_alternation_and_paired_tools(final_reopened.messages());
}
