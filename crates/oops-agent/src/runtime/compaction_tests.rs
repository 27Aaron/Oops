use super::*;

#[tokio::test]
async fn reopen_and_fork_preserve_entry_ids_for_compaction_kept_tail() {
    let (dir, ws) = temp_ws("reopen_fork_compact");
    let store = SessionStore::new(dir.join("sessions"));
    let mut timeline = store.create(&ws, "test-model").unwrap();
    let _e1 = timeline
        .append_message(Message::user_text("turn 1"))
        .unwrap();
    let _e2 = timeline
        .append_message(Message::assistant(vec![ContentBlock::Text {
            text: "reply 1".into(),
        }]))
        .unwrap();
    let _e3 = timeline
        .append_message(Message::user_text("turn 2"))
        .unwrap();
    let e4 = timeline
        .append_message(Message::assistant(vec![ContentBlock::Text {
            text: "reply 2".into(),
        }]))
        .unwrap()
        .unwrap();
    let _e5 = timeline
        .append_message(Message::user_text("turn 3"))
        .unwrap();
    let _e6 = timeline
        .append_message(Message::assistant(vec![ContentBlock::Text {
            text: "reply 3".into(),
        }]))
        .unwrap();
    let session_id = timeline.session_id().unwrap().clone();
    drop(timeline);

    let reopened_timeline = store.open(&ws, &session_id).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        (0, text_resp("summary after reopen")),
        (0, text_resp("summary after fork")),
    ]));
    let mut handle = spawn_session(
        provider,
        SessionConfig {
            workspace: ws.clone(),
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 5,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: 8,
            thinking: None,
            tools: ToolRegistry::default(),
            permission_mode: PermissionMode::Yolo,
            timeline: reopened_timeline,
        },
    );
    assert!(matches!(
        handle.events.recv().await,
        Some(Event::SessionOpened { .. })
    ));

    handle.commands.send(Command::Compact).await.unwrap();
    let ev = handle.events.recv().await.unwrap();
    assert!(matches!(
        ev,
        Event::Compacted {
            entry_id: Some(_),
            kept_messages: 2,
            ..
        }
    ));

    let after_reopen_compact = store.open(&ws, &session_id).unwrap();
    assert!(
        after_reopen_compact
            .messages()
            .iter()
            .any(|m| *m == Message::user_text("turn 3")),
        "expected kept tail turn 3 after reopen+compact, got: {:?}",
        after_reopen_compact.messages()
    );

    handle
        .commands
        .send(Command::Fork {
            entry_id: e4.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(
        handle.events.recv().await,
        Some(Event::BranchSwitched {
            message_count: 4,
            ..
        })
    ));

    handle.commands.send(Command::Compact).await.unwrap();
    let ev2 = handle.events.recv().await.unwrap();
    assert!(matches!(
        ev2,
        Event::Compacted {
            entry_id: Some(_),
            kept_messages: 2,
            ..
        }
    ));

    handle.commands.send(Command::Shutdown).await.unwrap();
    while handle.events.recv().await.is_some() {}

    let after_fork_compact = store.open(&ws, &session_id).unwrap();
    assert!(
        after_fork_compact
            .messages()
            .iter()
            .any(|m| *m == Message::user_text("turn 2")),
        "expected kept tail turn 2 after fork+compact, got: {:?}",
        after_fork_compact.messages()
    );
}

#[tokio::test]
async fn multi_turn_continuation_preserves_alternation_after_max_turns_cancel_and_step_error() {
    let (dir, ws) = temp_ws("h7_alternation");
    let store = SessionStore::new(dir.join("sessions"));
    let timeline = store.create(&ws, "test-model").unwrap();
    let session_id = timeline.session_id().unwrap().clone();

    let provider = Arc::new(ResultScriptedProvider::new(vec![
        (0, Ok(tool_resp(vec![("c1", "slow_echo", "{}")]))),
        (0, Ok(text_resp("recovered after max_turns"))),
    ]));
    let mut handle = spawn_session(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        SessionConfig {
            workspace: ws.clone(),
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 1,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: ToolRegistry::new(vec![Arc::new(SlowEchoTool { delay_ms: 5 })]),
            permission_mode: PermissionMode::Yolo,
            timeline,
        },
    );
    assert!(matches!(
        handle.events.recv().await,
        Some(Event::SessionOpened { .. })
    ));
    handle
        .commands
        .send(Command::Prompt { text: "t1".into() })
        .await
        .unwrap();
    while let Some(ev) = handle.events.recv().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle
        .commands
        .send(Command::Prompt { text: "t2".into() })
        .await
        .unwrap();
    while let Some(ev) = handle.events.recv().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    {
        let reqs = provider.seen_requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_strict_alternation_and_paired_tools(&reqs[1]);
    }
    handle.commands.send(Command::Shutdown).await.unwrap();
    while handle.events.recv().await.is_some() {}
    let reopened = store.open(&ws, &session_id).unwrap();
    assert_strict_alternation_and_paired_tools(reopened.messages());

    let provider2 = Arc::new(ResultScriptedProvider::new(vec![
        (0, Ok(tool_resp(vec![("c2", "slow_echo", "{}")]))),
        (0, Err(OopsError::Network("upstream failed".into()))),
        (0, Ok(tool_resp(vec![("c3", "slow_echo", "{}")]))),
        (0, Ok(text_resp("all good"))),
    ]));
    let mut handle2 = spawn_session(
        Arc::clone(&provider2) as Arc<dyn LlmProvider>,
        SessionConfig {
            workspace: ws,
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 5,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: ToolRegistry::new(vec![Arc::new(SlowEchoTool { delay_ms: 80 })]),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::default(),
        },
    );
    handle2
        .commands
        .send(Command::Prompt {
            text: "err turn".into(),
        })
        .await
        .unwrap();
    while let Some(ev) = handle2.events.recv().await {
        if matches!(ev, Event::Error { .. }) {
            break;
        }
    }
    handle2
        .commands
        .send(Command::Prompt {
            text: "cancel tool turn".into(),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    handle2.commands.send(Command::Cancel).await.unwrap();
    while let Some(ev) = handle2.events.recv().await {
        if matches!(
            ev,
            Event::TurnCompleted {
                stop_reason: StopReason::Cancelled,
                ..
            }
        ) {
            break;
        }
    }
    handle2
        .commands
        .send(Command::Prompt {
            text: "final continue".into(),
        })
        .await
        .unwrap();
    while let Some(ev) = handle2.events.recv().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    {
        let reqs = provider2.seen_requests.lock().unwrap();
        assert_eq!(reqs.len(), 4);
        for req in reqs.iter() {
            assert_strict_alternation_and_paired_tools(req);
        }
    }
    handle2.commands.send(Command::Shutdown).await.unwrap();
}

#[tokio::test]
async fn auto_compact_failure_emits_warning_and_fatal_error_clears_follow_ups() {
    let (_dir, ws) = temp_ws("h8_warning_and_followups");

    let provider = Arc::new(ResultScriptedProvider::new(vec![
        (0, Err(OopsError::Network("summary timeout".into()))),
        (0, Ok(text_resp("turn succeeded anyway"))),
    ]));
    let mut handle = spawn_session(
        provider,
        SessionConfig {
            workspace: ws.clone(),
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 3,
            context_window: 100,
            keep_recent_tokens: 10,
            thinking: None,
            tools: ToolRegistry::default(),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::in_memory(vec![
                Message::user_text("a".repeat(200)),
                Message::assistant(vec![ContentBlock::Text {
                    text: "b".repeat(200),
                }]),
                Message::user_text("recent u"),
                Message::assistant(vec![ContentBlock::Text {
                    text: "recent a".into(),
                }]),
            ]),
        },
    );

    handle
        .commands
        .send(Command::Prompt {
            text: "next".into(),
        })
        .await
        .unwrap();

    let mut saw_warning = false;
    let mut saw_error = false;
    let mut saw_completed = false;
    while let Some(ev) = handle.events.recv().await {
        match ev {
            Event::Warning { message } => {
                assert!(message.contains("auto compaction failed"));
                saw_warning = true;
            }
            Event::Error { .. } => saw_error = true,
            Event::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                ..
            } => {
                saw_completed = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_warning);
    assert!(!saw_error);
    assert!(saw_completed);
    handle.commands.send(Command::Shutdown).await.unwrap();

    let provider2 = Arc::new(ResultScriptedProvider::new(vec![(
        60,
        Err(OopsError::Network("fatal llm failure".into())),
    )]));
    let mut handle2 = spawn_session(
        Arc::clone(&provider2) as Arc<dyn LlmProvider>,
        SessionConfig {
            workspace: ws,
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 3,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: ToolRegistry::default(),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::default(),
        },
    );
    handle2
        .commands
        .send(Command::Prompt {
            text: "will fail".into(),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    handle2
        .commands
        .send(Command::FollowUp {
            text: "should be dropped".into(),
        })
        .await
        .unwrap();

    let mut saw_fatal = false;
    while let Some(ev) = handle2.events.recv().await {
        if matches!(ev, Event::Error { .. }) {
            saw_fatal = true;
            break;
        }
    }
    assert!(saw_fatal);
    handle2.commands.send(Command::Shutdown).await.unwrap();
    while let Some(ev) = handle2.events.recv().await {
        assert!(
            !matches!(ev, Event::TurnStarted { .. }),
            "queued follow_up should have been cleared after fatal error"
        );
    }
    assert_eq!(provider2.seen_requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn closing_event_rx_aborts_approval_wait_and_tool_loop_immediately() {
    let (dir, ws) = temp_ws("h9_event_rx_closed");

    let provider = Arc::new(ScriptedProvider::new(vec![
        (
            30,
            tool_resp(vec![(
                "c1",
                "write",
                r#"{"path":"never.txt","content":"no"}"#,
            )]),
        ),
        (0, text_resp("should never run")),
    ]));
    let handle = spawn_session(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        SessionConfig {
            workspace: ws.clone(),
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 5,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: default_tools(),
            permission_mode: PermissionMode::Default,
            timeline: SessionTimeline::default(),
        },
    );
    let SessionHandle {
        commands,
        mut events,
        ..
    } = handle;
    commands
        .send(Command::Prompt {
            text: "write file".into(),
        })
        .await
        .unwrap();
    assert!(matches!(
        events.recv().await,
        Some(Event::TurnStarted { .. })
    ));
    // 丢弃 events 但保留 commands，验证 Actor 会主动退出并关闭 cmd_rx。
    drop(events);
    tokio::time::timeout(Duration::from_secs(2), commands.closed())
        .await
        .expect("actor should exit promptly when event_rx is dropped");
    assert!(!dir.join("never.txt").exists());
    assert_eq!(provider.seen_requests.lock().unwrap().len(), 1);

    let provider2 = Arc::new(ScriptedProvider::new(vec![
        (0, tool_resp(vec![("c1", "slow_echo", r#"{"step":1}"#)])),
        (0, text_resp("step 2 must not be called")),
    ]));
    let handle2 = spawn_session(
        Arc::clone(&provider2) as Arc<dyn LlmProvider>,
        SessionConfig {
            workspace: ws,
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 5,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: ToolRegistry::new(vec![Arc::new(SlowEchoTool { delay_ms: 80 })]),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::default(),
        },
    );
    let SessionHandle {
        commands: cmd2,
        events: mut ev2,
        ..
    } = handle2;
    cmd2.send(Command::Prompt {
        text: "loop".into(),
    })
    .await
    .unwrap();
    assert!(matches!(ev2.recv().await, Some(Event::TurnStarted { .. })));
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(ev2);
    tokio::time::timeout(Duration::from_secs(2), cmd2.closed())
        .await
        .expect("actor should abort tool loop promptly when event_rx closes");
    assert_eq!(provider2.seen_requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn active_turn_warns_on_blocked_cmds_concatenates_steers_and_clears_on_cancel() {
    let (_dir, ws) = temp_ws("m8_active_turn_cmds");

    let provider = Arc::new(ScriptedProvider::new(vec![
        (
            0,
            tool_resp(vec![
                ("c1", "slow_echo", r#"{"n":1}"#),
                ("c2", "slow_echo", r#"{"n":2}"#),
            ]),
        ),
        (0, text_resp("steered reply")),
    ]));
    let mut handle = spawn_session(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        SessionConfig {
            workspace: ws.clone(),
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 5,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: ToolRegistry::new(vec![Arc::new(SlowEchoTool { delay_ms: 80 })]),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::default(),
        },
    );

    handle
        .commands
        .send(Command::Prompt { text: "go".into() })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    handle.commands.send(Command::Compact).await.unwrap();
    handle.commands.send(Command::Tree).await.unwrap();
    handle
        .commands
        .send(Command::Fork {
            entry_id: EntryId::from_seq(1),
        })
        .await
        .unwrap();
    handle
        .commands
        .send(Command::ApproveTool {
            tool_use_id: ToolCallId::parse("mismatch").unwrap(),
            decision: ApprovalDecision::AllowOnce,
        })
        .await
        .unwrap();
    handle
        .commands
        .send(Command::Steer {
            text: "first steer".into(),
        })
        .await
        .unwrap();
    handle
        .commands
        .send(Command::Steer {
            text: "second steer".into(),
        })
        .await
        .unwrap();

    let mut warnings = Vec::new();
    while let Some(ev) = handle.events.recv().await {
        match ev {
            Event::Warning { message } => warnings.push(message),
            Event::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    assert_eq!(warnings.len(), 4, "expected 4 warnings, got {warnings:?}");
    assert!(warnings.iter().any(|w| w.contains("compact")));
    assert!(warnings.iter().any(|w| w.contains("tree")));
    assert!(warnings.iter().any(|w| w.contains("fork")));
    assert!(warnings.iter().any(|w| w.contains("approval")));

    {
        let reqs = provider.seen_requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let steer_msg = reqs[1].last().unwrap();
        assert!(matches!(
            steer_msg.content.last(),
            Some(ContentBlock::Text { text }) if text == "first steer\nsecond steer"
        ));
    }
    handle.commands.send(Command::Shutdown).await.unwrap();

    let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let provider2 = Arc::new(UncancelableSlowProvider {
        delay_ms: 60,
        polls,
    });
    let mut handle2 = spawn_session(
        provider2,
        SessionConfig {
            workspace: ws,
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 3,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: ToolRegistry::default(),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::default(),
        },
    );
    handle2
        .commands
        .send(Command::Prompt {
            text: "slow text".into(),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    handle2
        .commands
        .send(Command::Steer {
            text: "discarded steer".into(),
        })
        .await
        .unwrap();
    handle2
        .commands
        .send(Command::FollowUp {
            text: "discarded follow up".into(),
        })
        .await
        .unwrap();
    handle2.commands.send(Command::Cancel).await.unwrap();

    let mut saw_cancelled = false;
    while let Some(ev) = handle2.events.recv().await {
        if matches!(
            ev,
            Event::TurnCompleted {
                stop_reason: StopReason::Cancelled,
                ..
            }
        ) {
            saw_cancelled = true;
            break;
        }
    }
    assert!(saw_cancelled);
    handle2.commands.send(Command::Shutdown).await.unwrap();
    while let Some(ev) = handle2.events.recv().await {
        assert!(
            !matches!(ev, Event::TurnStarted { .. }),
            "cancelled text turn must clear follow_ups and discard pending_steer"
        );
    }
}
