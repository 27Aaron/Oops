use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event, RewindScope, ToolCallId, TurnId};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{
    CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
};
use crate::{AgentRuntime, SessionConfig, list_session_checkpoints};

struct ScriptedCheckpointProvider {
    steps: Mutex<Vec<Vec<ProviderEvent>>>,
    requests: Mutex<Vec<CompletionRequest>>,
}

impl ScriptedCheckpointProvider {
    fn new(steps: Vec<Vec<ProviderEvent>>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps),
            requests: Mutex::new(Vec::new()),
        })
    }
}

impl Provider for ScriptedCheckpointProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        self.requests.lock().expect("lock").push(request);
        let next = {
            let mut guard = self.steps.lock().expect("lock");
            if guard.is_empty() {
                vec![ProviderEvent::TextDelta("ok".to_string())]
            } else {
                guard.remove(0)
            }
        };
        Box::pin(async move {
            for ev in next {
                if tx.send(ev).await.is_err() {
                    return Ok(());
                }
            }
            Ok(())
        })
    }
}

async fn run_turn(session: &mut crate::SessionHandle, prompt: &str) -> TurnId {
    session
        .send(Command::SubmitPrompt {
            prompt: prompt.to_string(),
        })
        .await
        .expect("send prompt");
    let mut turn_id = None;
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::TurnStarted { turn_id: id } => turn_id = Some(id),
            Event::TurnCompleted { .. } => return turn_id.expect("turn id"),
            Event::TurnFailed { reason, .. } => panic!("turn failed: {reason}"),
            _ => {}
        }
    }
    panic!("session closed before turn completed");
}

#[tokio::test]
async fn rewind_restores_modified_removes_created_warns_on_bash_and_never_touches_git() {
    let ws = TempDir::new().expect("workspace");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(ws.path().join("a.txt"), "v1\n").expect("seed a.txt");

    // Initialize a real git repo to assert zero git index/stash/history contamination.
    let run_git = |args: &[&str]| {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(ws.path())
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    run_git(&["init", "-q"]);
    run_git(&["add", "a.txt"]);
    run_git(&["commit", "-q", "-m", "init"]);
    let head_before = run_git(&["rev-parse", "HEAD"]);

    let provider = ScriptedCheckpointProvider::new(vec![
        // Turn 1: baseline
        vec![ProviderEvent::TextDelta("turn 1 answer".to_string())],
        // Turn 2 step 1: write a.txt -> v2, create created.txt, run bash
        vec![
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-w1").expect("id"),
                name: "write".to_string(),
                arguments_json: r#"{"path":"a.txt","content":"v2\n"}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-w2").expect("id"),
                name: "write".to_string(),
                arguments_json: r#"{"path":"created.txt","content":"brand new\n"}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-sh").expect("id"),
                name: "bash".to_string(),
                arguments_json: r#"{"command":"echo side-effect"}"#.to_string(),
            }),
        ],
        vec![ProviderEvent::TextDelta("turn 2 answer".to_string())],
        // Turn 3 step 1: edit a.txt v2 -> v3
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call-e1").expect("id"),
            name: "edit".to_string(),
            arguments_json: r#"{"path":"a.txt","old_text":"v2","new_text":"v3"}"#.to_string(),
        })],
        vec![ProviderEvent::TextDelta("turn 3 answer".to_string())],
        // Turn 4 (post-rewind)
        vec![ProviderEvent::TextDelta("turn 4 after rewind".to_string())],
    ]);

    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(sessions.path().join("missing-global.md")),
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");
    let session_id = session.session_id().clone();
    let _ = session.next_event().await;

    let turn1 = run_turn(&mut session, "turn one").await;
    let _turn2 = run_turn(&mut session, "turn two").await;
    let _turn3 = run_turn(&mut session, "turn three").await;

    assert_eq!(
        std::fs::read_to_string(ws.path().join("a.txt")).expect("read a.txt"),
        "v3\n"
    );
    assert!(ws.path().join("created.txt").exists());

    let checkpoints = list_session_checkpoints(sessions.path(), &session_id);
    assert_eq!(checkpoints.len(), 3);
    assert_eq!(checkpoints[0].turn_id, turn1);
    assert!(
        checkpoints[0]
            .modified_files_after
            .contains(&"a.txt".to_string())
    );
    assert!(
        checkpoints[0]
            .modified_files_after
            .contains(&"created.txt".to_string())
    );
    assert!(checkpoints[0].had_bash_after);

    // Rewind both conversation and files back to turn 1.
    session
        .send(Command::Rewind {
            target_turn_id: turn1.clone(),
            scope: RewindScope::Both,
        })
        .await
        .expect("send rewind");
    match session.next_event().await {
        Some(Event::SessionRewound {
            target_turn_id,
            scope,
            restored_files,
            removed_files,
            bash_side_effect_warning,
            history_items,
        }) => {
            assert_eq!(target_turn_id, turn1);
            assert_eq!(scope, RewindScope::Both);
            assert_eq!(restored_files, vec!["a.txt".to_string()]);
            assert_eq!(removed_files, vec!["created.txt".to_string()]);
            assert!(bash_side_effect_warning);
            assert!(history_items.iter().any(|item| matches!(
                item,
                oops_proto::HistoryItem::Assistant { content } if content == "turn 1 answer"
            )));
            assert!(!history_items.iter().any(|item| matches!(
                item,
                oops_proto::HistoryItem::Assistant { content } if content.contains("turn 2") || content.contains("turn 3")
            )));
        }
        other => panic!("expected SessionRewound, got {other:?}"),
    }

    // Disk files restored to exact v1 state, created.txt removed, git untouched!
    assert_eq!(
        std::fs::read_to_string(ws.path().join("a.txt")).expect("restored a.txt"),
        "v1\n"
    );
    assert!(!ws.path().join("created.txt").exists());
    assert_eq!(run_git(&["rev-parse", "HEAD"]), head_before);
    assert_eq!(run_git(&["status", "--short"]), "");
    assert_eq!(run_git(&["stash", "list"]), "");

    // Next turn only sees turn 1 in conversation history.
    let _turn4 = run_turn(&mut session, "after rewind").await;
    session.shutdown().await.expect("shutdown");

    let reqs = provider.requests.lock().expect("lock");
    let post_rewind_req = reqs.last().expect("post rewind req");
    assert!(post_rewind_req.messages.iter().any(|m| matches!(
        m,
        Message::Assistant { content, .. } if content == "turn 1 answer"
    )));
    assert!(!post_rewind_req.messages.iter().any(|m| matches!(
        m,
        Message::Assistant { content, .. } if content.contains("turn 2") || content.contains("turn 3")
    )));
}

#[tokio::test]
async fn rewind_preserves_history_fidelity_resets_scoped_instructions_and_delete_cleans_checkpoints()
 {
    let ws = TempDir::new().expect("workspace");
    let sessions = TempDir::new().expect("sessions");
    std::fs::create_dir_all(ws.path().join("sub")).expect("mkdir sub");
    std::fs::write(ws.path().join("small.txt"), "INLINE_BODY\n").expect("write small");
    std::fs::write(ws.path().join("sub/AGENTS.md"), "SUB_RULE_42\n").expect("write sub agents");
    std::fs::write(ws.path().join("sub/data.txt"), "hello sub\n").expect("write data");
    std::fs::write(ws.path().join("a.txt"), "v1\n").expect("write a");

    let provider = ScriptedCheckpointProvider::new(vec![
        // Turn 1: read small.txt
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call-r1").expect("id"),
            name: "read".to_string(),
            arguments_json: r#"{"path":"small.txt"}"#.to_string(),
        })],
        vec![ProviderEvent::TextDelta("turn 1 done".to_string())],
        // Turn 2: read sub/data.txt (triggers scoped sub/AGENTS.md) and mutate a.txt
        vec![
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-r2").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"sub/data.txt"}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-w2").expect("id"),
                name: "write".to_string(),
                arguments_json: r#"{"path":"a.txt","content":"v2\n"}"#.to_string(),
            }),
        ],
        vec![ProviderEvent::TextDelta("turn 2 done".to_string())],
        // Turn 3 (after rewind): read sub/data.txt again -> must re-inject SUB_RULE_42
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call-r3").expect("id"),
            name: "read".to_string(),
            arguments_json: r#"{"path":"sub/data.txt"}"#.to_string(),
        })],
        vec![ProviderEvent::TextDelta("turn 3 done".to_string())],
    ]);

    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(sessions.path().join("missing-global.md")),
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");
    let session_id = session.session_id().clone();
    let _ = session.next_event().await;

    let turn1 = run_turn(&mut session, "check @small.txt").await;
    session
        .send(Command::RunLocalShell {
            command: "echo local-ok".to_string(),
        })
        .await
        .expect("send local shell");
    while let Some(ev) = session.next_event().await {
        if matches!(ev, Event::LocalShellCompleted { .. }) {
            break;
        }
    }
    let _turn2 = run_turn(&mut session, "turn two").await;

    // Checkpoint preview for turn 1 must keep raw prompt, not expanded mention text.
    let cps = list_session_checkpoints(sessions.path(), &session_id);
    assert_eq!(cps[0].prompt_preview, "check @small.txt");

    session
        .send(Command::Rewind {
            target_turn_id: turn1.clone(),
            scope: RewindScope::Both,
        })
        .await
        .expect("send rewind");
    let history_items = match session.next_event().await {
        Some(Event::SessionRewound { history_items, .. }) => history_items,
        other => panic!("expected SessionRewound, got {other:?}"),
    };

    // Live rewind must preserve raw unexpanded user prompt and exact ToolKind/summary.
    assert!(history_items.iter().any(|item| matches!(
        item,
        oops_proto::HistoryItem::User { content } if content == "check @small.txt"
    )));
    assert!(!history_items.iter().any(|item| matches!(
        item,
        oops_proto::HistoryItem::User { content } if content.contains("INLINE_BODY")
    )));
    assert!(history_items.iter().any(|item| matches!(
        item,
        oops_proto::HistoryItem::Tool {
            tool: oops_proto::ToolKind::Read,
            summary,
            ..
        } if summary == "read"
    )));

    // After rewinding past Turn 2 (which loaded sub/AGENTS.md), Turn 3 reading sub/data.txt
    // must re-inject SUB_RULE_42 because loaded_instruction_dirs was cleared.
    session
        .send(Command::SubmitPrompt {
            prompt: "re-read sub".to_string(),
        })
        .await
        .expect("send turn 3");
    let mut reinjected = false;
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::ToolCallCompleted {
                tool_call_id,
                output,
                ..
            } if tool_call_id.as_str() == "call-r3" => {
                reinjected = output.contains("SUB_RULE_42");
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("turn 3 failed: {reason}"),
            _ => {}
        }
    }
    assert!(
        reinjected,
        "scoped subdirectory AGENTS.md must be re-injected after rewind"
    );

    session.shutdown().await.expect("shutdown");

    // Deleting the session must also delete `<session_id>.checkpoints`.
    let cp_dir = crate::checkpoint::checkpoints_dir(sessions.path(), &session_id);
    assert!(cp_dir.exists(), "checkpoint dir should exist before delete");
    crate::delete_session(sessions.path(), &session_id)
        .await
        .expect("delete session");
    assert!(
        !cp_dir.exists(),
        "delete_session must clean up associated checkpoint snapshots"
    );
}

#[tokio::test]
async fn rewind_both_does_not_mutate_workspace_files_when_journal_append_fails() {
    use crate::actor::SessionActor;
    use crate::journal::SessionJournal;
    use crate::permission::PermissionGate;
    use crate::workspace::Workspace;
    use oops_proto::{SessionId, TokenUsage};

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(ws.path().join("a.txt"), "v1\n").expect("seed");

    let session_id = SessionId::generate();
    let mut journal = SessionJournal::create(
        sessions.path(),
        &session_id,
        Config::default().provider,
        &Config::default().model,
        ws.path(),
    )
    .await
    .expect("journal");
    journal.set_fail_on_session_rewound(true);

    let provider = ScriptedCheckpointProvider::new(vec![
        vec![ProviderEvent::TextDelta("turn 1".to_string())],
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call-w").expect("id"),
            name: "write".to_string(),
            arguments_json: r#"{"path":"a.txt","content":"v2\n"}"#.to_string(),
        })],
        vec![ProviderEvent::TextDelta("turn 2".to_string())],
    ]);

    let (cmd_tx, cmd_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(32);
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
    let _ = event_rx.recv().await; // SessionStarted

    // Turn 1
    cmd_tx
        .send(Command::SubmitPrompt {
            prompt: "one".to_string(),
        })
        .await
        .expect("send 1");
    let mut turn1 = None;
    while let Some(ev) = event_rx.recv().await {
        match ev {
            Event::TurnStarted { turn_id } => turn1 = Some(turn_id),
            Event::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    let turn1 = turn1.expect("turn1");

    // Turn 2 mutates a.txt -> v2
    cmd_tx
        .send(Command::SubmitPrompt {
            prompt: "two".to_string(),
        })
        .await
        .expect("send 2");
    while let Some(ev) = event_rx.recv().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    assert_eq!(
        std::fs::read_to_string(ws.path().join("a.txt")).expect("read v2"),
        "v2\n"
    );

    // Attempt Rewind Both -> journal fails -> workspace files & checkpoints MUST remain untouched!
    cmd_tx
        .send(Command::Rewind {
            target_turn_id: turn1,
            scope: RewindScope::Both,
        })
        .await
        .expect("send rewind");
    match event_rx.recv().await {
        Some(Event::CommandRejected { reason }) => {
            assert!(
                reason.contains("failed to persist rewind entry"),
                "got: {reason}"
            );
        }
        other => panic!("expected CommandRejected, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(ws.path().join("a.txt")).expect("read still v2"),
        "v2\n",
        "workspace file must not be mutated when journal append fails"
    );
    assert_eq!(
        list_session_checkpoints(sessions.path(), &session_id).len(),
        2,
        "checkpoint manifest must not be truncated when journal append fails"
    );

    cancel.cancel();
    let _ = task.await;
}
