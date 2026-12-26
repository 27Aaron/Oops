use std::fs;
use std::sync::Mutex;
use std::time::Duration;

use oops_proto::{ApprovalPreview, EntryId, ErrorCode, ToolSpec};

use super::*;
use crate::config::DEFAULT_CONTEXT_WINDOW;
use crate::llm::{BoxFuture, CompletionResponse};
use crate::session::SessionStore;
use crate::test_support::TestDir;
use crate::tools::{Tool, default_tools};

struct ScriptedProvider {
    responses: Mutex<VecDeque<(u64, CompletionResponse)>>,
    seen_requests: Mutex<Vec<Vec<Message>>>,
}

impl ScriptedProvider {
    fn new(items: Vec<(u64, CompletionResponse)>) -> Self {
        Self {
            responses: Mutex::new(items.into()),
            seen_requests: Mutex::new(Vec::new()),
        }
    }
}

impl LlmProvider for ScriptedProvider {
    fn stream_completion<'a>(
        &'a self,
        request: &'a CompletionRequest,
        events: &'a mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<CompletionResponse, OopsError>> {
        Box::pin(async move {
            self.seen_requests
                .lock()
                .unwrap()
                .push(request.messages.clone());
            let (delay_ms, resp) = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected LLM call");
            if delay_ms > 0 {
                tokio::select! {
                    _ = cancel.cancelled() => return Err(OopsError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                }
            }
            for block in &resp.message.content {
                if let ContentBlock::Text { text } = block {
                    let _ = events.send(Event::TextDelta { text: text.clone() }).await;
                }
            }
            Ok(resp)
        })
    }
}

struct SlowEchoTool {
    delay_ms: u64,
}

impl Tool for SlowEchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "slow_echo".into(),
            description: "echo after delay".into(),
            input_schema_json: r#"{"type":"object"}"#.into(),
        }
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        Box::pin(async move {
            tokio::select! {
                _ = ctx.cancel.cancelled() => return Err(OopsError::Cancelled),
                _ = tokio::time::sleep(Duration::from_millis(self.delay_ms)) => {}
            }
            Ok(ToolOutput::ok(format!("echo:{input_json}")))
        })
    }
}

fn temp_ws(tag: &str) -> (TestDir, WorkspaceRoot) {
    let dir = TestDir::new(tag);
    let ws = dir.workspace();
    (dir, ws)
}

fn text_resp(text: &str) -> CompletionResponse {
    CompletionResponse {
        message: Message::assistant(vec![ContentBlock::Text { text: text.into() }]),
        stop_reason: StopReason::EndTurn,
        usage: TokenUsage {
            input_tokens: 5,
            output_tokens: 3,
            ..Default::default()
        },
    }
}

fn tool_resp(calls: Vec<(&str, &str, &str)>) -> CompletionResponse {
    CompletionResponse {
        message: Message::assistant(
            calls
                .into_iter()
                .map(|(id, name, input)| ContentBlock::ToolUse {
                    id: ToolCallId::parse(id).unwrap(),
                    name: name.into(),
                    input_json: input.into(),
                })
                .collect(),
        ),
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage {
            input_tokens: 10,
            output_tokens: 4,
            ..Default::default()
        },
    }
}

#[tokio::test]
async fn runs_multi_turn_tool_loop_and_flushes_before_turn_completed() {
    let (dir, ws) = temp_ws("loop");
    fs::write(dir.join("hello.txt"), "world\n").unwrap();
    let store = SessionStore::new(dir.join("sessions"));
    let timeline = store.create(&ws, "test-model").unwrap();
    let session_id = timeline.session_id().unwrap().clone();

    let provider = Arc::new(ScriptedProvider::new(vec![
        (
            0,
            tool_resp(vec![("c1", "read", r#"{"path":"hello.txt"}"#)]),
        ),
        (0, text_resp("file says world")),
    ]));

    let mut handle = spawn_session(
        provider,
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
            timeline,
        },
    );

    assert!(matches!(
        handle.events.recv().await,
        Some(Event::SessionOpened { .. })
    ));
    handle
        .commands
        .send(Command::Prompt {
            text: "read hello.txt".into(),
        })
        .await
        .unwrap();

    let mut saw_tool_ok = false;
    while let Some(ev) = handle.events.recv().await {
        match ev {
            Event::ToolExecutionCompleted {
                is_error, output, ..
            } => {
                assert!(!is_error);
                assert!(output.contains("1| world"));
                saw_tool_ok = true;
            }
            Event::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                usage,
                ..
            } => {
                assert_eq!(usage.input_tokens, 15);
                assert_eq!(usage.output_tokens, 7);
                let reopened = store.open(&ws, &session_id).unwrap();
                assert_eq!(reopened.messages().len(), 4);
                break;
            }
            _ => {}
        }
    }
    assert!(saw_tool_ok);

    handle.commands.send(Command::Shutdown).await.unwrap();
}

#[tokio::test]
async fn steer_skips_remaining_tools_and_preserves_role_alternation() {
    let (_dir, ws) = temp_ws("steer");
    let provider = Arc::new(ScriptedProvider::new(vec![
        (
            0,
            tool_resp(vec![
                ("c1", "slow_echo", r#"{"n":1}"#),
                ("c2", "slow_echo", r#"{"n":2}"#),
            ]),
        ),
        (0, text_resp("redirected")),
    ]));

    let mut handle = spawn_session(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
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

    handle
        .commands
        .send(Command::Prompt {
            text: "run both".into(),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    handle
        .commands
        .send(Command::Steer {
            text: "stop and answer".into(),
        })
        .await
        .unwrap();

    let mut results = Vec::new();
    while let Some(ev) = handle.events.recv().await {
        match ev {
            Event::ToolExecutionCompleted {
                id,
                output,
                is_error,
                ..
            } => results.push((id, output, is_error)),
            Event::TurnCompleted { .. } => break,
            _ => {}
        }
    }

    assert_eq!(results.len(), 2);
    assert!(!results[0].2);
    assert!(results[1].2);
    assert!(results[1].1.contains("steering"));

    {
        let reqs = provider.seen_requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let second_msgs = &reqs[1];
        assert_eq!(second_msgs.len(), 3);
        assert_eq!(second_msgs[2].role, Role::User);
        assert!(matches!(
            second_msgs[2].content.last(),
            Some(ContentBlock::Text { text }) if text == "stop and answer"
        ));
    }

    handle.commands.send(Command::Shutdown).await.unwrap();
}

#[tokio::test]
async fn follow_up_runs_after_active_turn_and_respects_max_turns() {
    let (_dir, ws) = temp_ws("followup");
    let provider = Arc::new(ScriptedProvider::new(vec![
        (60, text_resp("first")),
        (0, text_resp("second")),
    ]));

    let mut handle = spawn_session(
        provider,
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

    handle
        .commands
        .send(Command::Prompt { text: "one".into() })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    handle
        .commands
        .send(Command::FollowUp { text: "two".into() })
        .await
        .unwrap();

    let mut texts = Vec::new();
    let mut completed = 0;
    while let Some(ev) = handle.events.recv().await {
        match ev {
            Event::TextDelta { text } => texts.push(text),
            Event::TurnCompleted { .. } => {
                completed += 1;
                if completed == 2 {
                    break;
                }
            }
            _ => {}
        }
    }
    assert_eq!(texts, vec!["first", "second"]);

    handle.commands.send(Command::Shutdown).await.unwrap();
}

#[tokio::test]
async fn enforces_max_turns_and_cancels_running_tool() {
    let (_dir, ws) = temp_ws("cancel_and_limit");
    let provider = Arc::new(ScriptedProvider::new(vec![(
        0,
        tool_resp(vec![("c1", "slow_echo", "{}")]),
    )]));

    let mut handle = spawn_session(
        provider,
        SessionConfig {
            workspace: ws.clone(),
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 1,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: ToolRegistry::new(vec![Arc::new(SlowEchoTool { delay_ms: 10 })]),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::default(),
        },
    );

    handle
        .commands
        .send(Command::Prompt { text: "go".into() })
        .await
        .unwrap();
    let mut stop = None;
    while let Some(ev) = handle.events.recv().await {
        if let Event::TurnCompleted { stop_reason, .. } = ev {
            stop = Some(stop_reason);
            break;
        }
    }
    assert_eq!(stop, Some(StopReason::MaxTurns));
    handle.commands.send(Command::Shutdown).await.unwrap();

    let provider2 = Arc::new(ScriptedProvider::new(vec![(
        0,
        tool_resp(vec![("c1", "slow_echo", "{}")]),
    )]));
    let mut handle2 = spawn_session(
        provider2,
        SessionConfig {
            workspace: ws,
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 5,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: ToolRegistry::new(vec![Arc::new(SlowEchoTool { delay_ms: 5_000 })]),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::default(),
        },
    );
    handle2
        .commands
        .send(Command::Prompt {
            text: "slow".into(),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    handle2.commands.send(Command::Cancel).await.unwrap();

    let mut cancelled_stop = None;
    while let Some(ev) = handle2.events.recv().await {
        if let Event::TurnCompleted { stop_reason, .. } = ev {
            cancelled_stop = Some(stop_reason);
            break;
        }
    }
    assert_eq!(cancelled_stop, Some(StopReason::Cancelled));
    handle2.commands.send(Command::Shutdown).await.unwrap();
}

#[tokio::test]
async fn approval_flow_supports_deny_and_allow_session() {
    let (dir, ws) = temp_ws("approval");
    let provider = Arc::new(ScriptedProvider::new(vec![
        (
            0,
            tool_resp(vec![
                ("c1", "write", r#"{"path":"a.txt","content":"nope"}"#),
                ("c2", "write", r#"{"path":"b.txt","content":"yes1"}"#),
                ("c3", "write", r#"{"path":"c.txt","content":"yes2"}"#),
            ]),
        ),
        (0, text_resp("done")),
    ]));

    let mut handle = spawn_session(
        provider,
        SessionConfig {
            workspace: ws,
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

    handle
        .commands
        .send(Command::Prompt {
            text: "write files".into(),
        })
        .await
        .unwrap();

    let mut approval_prompts = 0;
    while let Some(ev) = handle.events.recv().await {
        match ev {
            Event::ApprovalRequired {
                tool_use_id,
                tool_name,
                preview,
            } => {
                approval_prompts += 1;
                assert_eq!(tool_name, "write");
                assert!(matches!(preview, ApprovalPreview::Diff { .. }));
                let decision = if tool_use_id == ToolCallId::parse("c1").unwrap() {
                    ApprovalDecision::Deny {
                        reason: Some("not a.txt".into()),
                    }
                } else {
                    ApprovalDecision::AllowSession
                };
                handle
                    .commands
                    .send(Command::ApproveTool {
                        tool_use_id,
                        decision,
                    })
                    .await
                    .unwrap();
            }
            Event::TurnCompleted { .. } => break,
            _ => {}
        }
    }

    assert_eq!(approval_prompts, 2);
    assert!(!dir.join("a.txt").exists());
    assert_eq!(fs::read_to_string(dir.join("b.txt")).unwrap(), "yes1");
    assert_eq!(fs::read_to_string(dir.join("c.txt")).unwrap(), "yes2");

    handle.commands.send(Command::Shutdown).await.unwrap();
}

#[tokio::test]
async fn approval_wait_responds_to_cancel_and_mode_switch() {
    let (dir, ws) = temp_ws("approval_ctrl");
    let provider = Arc::new(ScriptedProvider::new(vec![
        (
            0,
            tool_resp(vec![("c1", "write", r#"{"path":"ok.txt","content":"hi"}"#)]),
        ),
        (0, text_resp("written")),
    ]));

    let mut handle = spawn_session(
        provider,
        SessionConfig {
            workspace: ws,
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

    handle
        .commands
        .send(Command::Prompt { text: "go".into() })
        .await
        .unwrap();

    while let Some(ev) = handle.events.recv().await {
        match ev {
            Event::ApprovalRequired { .. } => {
                handle
                    .commands
                    .send(Command::SetPermissionMode {
                        mode: PermissionMode::AutoEdit,
                    })
                    .await
                    .unwrap();
            }
            Event::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                ..
            } => break,
            _ => {}
        }
    }
    assert_eq!(fs::read_to_string(dir.join("ok.txt")).unwrap(), "hi");

    handle.commands.send(Command::Shutdown).await.unwrap();
}

#[tokio::test]
async fn manual_and_auto_compaction_persists_entry() {
    let (dir, ws) = temp_ws("compact_rt");
    let store = SessionStore::new(dir.join("sessions"));
    let timeline = store.create(&ws, "test-model").unwrap();
    let session_id = timeline.session_id().unwrap().clone();

    let provider = Arc::new(ScriptedProvider::new(vec![
        (0, text_resp("reply 1")),
        (0, text_resp("reply 2")),
        (0, text_resp("compacted summary text")),
        (0, text_resp("reply 3")),
    ]));

    let mut handle = spawn_session(
        provider,
        SessionConfig {
            workspace: ws.clone(),
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 5,
            context_window: 10_000,
            keep_recent_tokens: 10,
            thinking: None,
            tools: ToolRegistry::default(),
            permission_mode: PermissionMode::Yolo,
            timeline,
        },
    );

    assert!(matches!(
        handle.events.recv().await,
        Some(Event::SessionOpened { .. })
    ));

    for prompt in ["first prompt", "second prompt"] {
        handle
            .commands
            .send(Command::Prompt {
                text: prompt.into(),
            })
            .await
            .unwrap();
        while let Some(ev) = handle.events.recv().await {
            if matches!(ev, Event::TurnCompleted { .. }) {
                break;
            }
        }
    }

    handle.commands.send(Command::Compact).await.unwrap();
    let compacted = handle.events.recv().await.unwrap();
    assert!(matches!(
        compacted,
        Event::Compacted {
            entry_id: Some(_),
            kept_messages: 2,
            ..
        }
    ));

    handle
        .commands
        .send(Command::Prompt {
            text: "third prompt".into(),
        })
        .await
        .unwrap();
    while let Some(ev) = handle.events.recv().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    let reopened = store.open(&ws, &session_id).unwrap();
    assert!(matches!(
        &reopened.messages()[0].content[0],
        ContentBlock::Text { text } if text.contains("compacted summary text")
    ));
    assert_eq!(
        reopened.messages().last().unwrap(),
        &Message::assistant(vec![ContentBlock::Text {
            text: "reply 3".into(),
        }])
    );

    handle.commands.send(Command::Shutdown).await.unwrap();
}

struct CountingSleep {
    sleep: std::pin::Pin<Box<tokio::time::Sleep>>,
    polls: Arc<std::sync::atomic::AtomicUsize>,
}

impl Future for CountingSleep {
    type Output = ();

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.sleep.as_mut().poll(cx)
    }
}

struct UncancelableSlowProvider {
    delay_ms: u64,
    polls: Arc<std::sync::atomic::AtomicUsize>,
}

impl LlmProvider for UncancelableSlowProvider {
    fn stream_completion<'a>(
        &'a self,
        _request: &'a CompletionRequest,
        _events: &'a mpsc::Sender<Event>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<CompletionResponse, OopsError>> {
        let polls = Arc::clone(&self.polls);
        let delay_ms = self.delay_ms;
        Box::pin(async move {
            CountingSleep {
                sleep: Box::pin(tokio::time::sleep(Duration::from_millis(delay_ms))),
                polls,
            }
            .await;
            Ok(text_resp("finished after delay"))
        })
    }
}

struct UncancelableSlowTool {
    name: &'static str,
    read_only: bool,
    delay_ms: u64,
    polls: Arc<std::sync::atomic::AtomicUsize>,
}

impl Tool for UncancelableSlowTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "ignores cancel briefly".into(),
            input_schema_json: r#"{"type":"object"}"#.into(),
        }
    }

    fn capability(&self) -> crate::tools::ToolCapability {
        if self.read_only {
            crate::tools::ToolCapability::ReadOnly
        } else {
            crate::tools::ToolCapability::Restricted
        }
    }

    fn execute<'a>(
        &'a self,
        _input_json: &'a str,
        _ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        let polls = Arc::clone(&self.polls);
        let delay_ms = self.delay_ms;
        Box::pin(async move {
            CountingSleep {
                sleep: Box::pin(tokio::time::sleep(Duration::from_millis(delay_ms))),
                polls,
            }
            .await;
            Ok(ToolOutput::ok("done"))
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn closed_cmd_rx_does_not_busy_loop_in_stream_or_tools() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (_dir, ws) = temp_ws("cmd_closed_no_spin");

    // 若存在紧循环，polls 会远超预期。
    let stream_polls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(UncancelableSlowProvider {
        delay_ms: 60,
        polls: Arc::clone(&stream_polls),
    });
    let handle = spawn_session(
        provider,
        SessionConfig {
            workspace: ws.clone(),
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
    let SessionHandle {
        commands,
        mut events,
        ..
    } = handle;
    commands
        .send(Command::Prompt { text: "hi".into() })
        .await
        .unwrap();
    assert!(matches!(
        events.recv().await,
        Some(Event::TurnStarted { .. })
    ));
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(commands);
    let mut saw_completed = false;
    while let Some(ev) = events.recv().await {
        if matches!(
            ev,
            Event::TurnCompleted {
                stop_reason: StopReason::Cancelled,
                ..
            }
        ) {
            saw_completed = true;
        }
    }
    assert!(saw_completed);
    assert!(
        stream_polls.load(Ordering::SeqCst) < 20,
        "stream select busy-looped: {} polls",
        stream_polls.load(Ordering::SeqCst)
    );

    let batch_polls = Arc::new(AtomicUsize::new(0));
    let provider2 = Arc::new(ScriptedProvider::new(vec![(
        0,
        tool_resp(vec![("c1", "read", "{}"), ("c2", "read", "{}")]),
    )]));
    let handle2 = spawn_session(
        provider2,
        SessionConfig {
            workspace: ws.clone(),
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 3,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: ToolRegistry::new(vec![Arc::new(UncancelableSlowTool {
                name: "read",
                read_only: true,
                delay_ms: 60,
                polls: Arc::clone(&batch_polls),
            })]),
            permission_mode: PermissionMode::Default,
            timeline: SessionTimeline::default(),
        },
    );
    let SessionHandle {
        commands: cmd2,
        events: mut ev2,
        ..
    } = handle2;
    cmd2.send(Command::Prompt {
        text: "batch".into(),
    })
    .await
    .unwrap();
    assert!(matches!(ev2.recv().await, Some(Event::TurnStarted { .. })));
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(cmd2);
    let mut saw_batch_cancel = false;
    while let Some(ev) = ev2.recv().await {
        if matches!(
            ev,
            Event::TurnCompleted {
                stop_reason: StopReason::Cancelled,
                ..
            }
        ) {
            saw_batch_cancel = true;
        }
    }
    assert!(saw_batch_cancel);
    assert!(
        batch_polls.load(Ordering::SeqCst) < 40,
        "batch select busy-looped: {} polls",
        batch_polls.load(Ordering::SeqCst)
    );

    let single_polls = Arc::new(AtomicUsize::new(0));
    let provider3 = Arc::new(ScriptedProvider::new(vec![(
        0,
        tool_resp(vec![("c1", "slow_single", "{}")]),
    )]));
    let handle3 = spawn_session(
        provider3,
        SessionConfig {
            workspace: ws,
            system_prompt: String::new(),
            max_tokens: 128,
            max_turns: 3,
            context_window: DEFAULT_CONTEXT_WINDOW,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: None,
            tools: ToolRegistry::new(vec![Arc::new(UncancelableSlowTool {
                name: "slow_single",
                read_only: false,
                delay_ms: 60,
                polls: Arc::clone(&single_polls),
            })]),
            permission_mode: PermissionMode::Yolo,
            timeline: SessionTimeline::default(),
        },
    );
    let SessionHandle {
        commands: cmd3,
        events: mut ev3,
        ..
    } = handle3;
    cmd3.send(Command::Prompt {
        text: "single".into(),
    })
    .await
    .unwrap();
    assert!(matches!(ev3.recv().await, Some(Event::TurnStarted { .. })));
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(cmd3);
    let mut saw_single_cancel = false;
    while let Some(ev) = ev3.recv().await {
        if matches!(
            ev,
            Event::TurnCompleted {
                stop_reason: StopReason::Cancelled,
                ..
            }
        ) {
            saw_single_cancel = true;
        }
    }
    assert!(saw_single_cancel);
    assert!(
        single_polls.load(Ordering::SeqCst) < 20,
        "single tool select busy-looped: {} polls",
        single_polls.load(Ordering::SeqCst)
    );
}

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

struct ResultScriptedProvider {
    responses: Mutex<VecDeque<(u64, Result<CompletionResponse, OopsError>)>>,
    seen_requests: Mutex<Vec<Vec<Message>>>,
}

impl ResultScriptedProvider {
    fn new(items: Vec<(u64, Result<CompletionResponse, OopsError>)>) -> Self {
        Self {
            responses: Mutex::new(items.into()),
            seen_requests: Mutex::new(Vec::new()),
        }
    }
}

impl LlmProvider for ResultScriptedProvider {
    fn stream_completion<'a>(
        &'a self,
        request: &'a CompletionRequest,
        events: &'a mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<CompletionResponse, OopsError>> {
        Box::pin(async move {
            self.seen_requests
                .lock()
                .unwrap()
                .push(request.messages.clone());
            let (delay_ms, item) = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected LLM call");
            if delay_ms > 0 {
                tokio::select! {
                    _ = cancel.cancelled() => return Err(OopsError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                }
            }
            if let Ok(ref resp) = item {
                for block in &resp.message.content {
                    if let ContentBlock::Text { text } = block {
                        let _ = events.send(Event::TextDelta { text: text.clone() }).await;
                    }
                }
            }
            item
        })
    }
}

fn assert_strict_alternation_and_paired_tools(messages: &[Message]) {
    assert!(!messages.is_empty());
    assert_eq!(messages[0].role, Role::User);
    for pair in messages.windows(2) {
        assert_ne!(
            pair[0].role, pair[1].role,
            "consecutive messages with same role: {messages:?}"
        );
        let tool_uses: Vec<&ToolCallId> = pair[0]
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolUse { id, .. } => Some(id),
                _ => None,
            })
            .collect();
        if !tool_uses.is_empty() {
            let tool_results: Vec<&ToolCallId> = pair[1]
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id),
                    _ => None,
                })
                .collect();
            assert_eq!(tool_uses, tool_results, "unpaired tool_use: {messages:?}");
        }
    }
    assert!(
        !messages
            .last()
            .unwrap()
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. })),
        "dangling tool_use at tail: {messages:?}"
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
