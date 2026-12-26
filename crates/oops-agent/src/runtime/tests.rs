use std::fs;
use std::sync::Mutex;
use std::time::Duration;

use oops_proto::{ApprovalDecision, ApprovalPreview, EntryId, ErrorCode, ToolSpec};

use super::*;
use crate::config::DEFAULT_CONTEXT_WINDOW;
use crate::llm::{BoxFuture, CompletionResponse};
use crate::session::SessionStore;
use crate::test_support::TestDir;
use crate::tools::{Tool, ToolContext, ToolOutput, default_tools};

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

#[path = "compaction_tests.rs"]
mod compaction_tests;
#[path = "durability_tests.rs"]
mod durability_tests;
