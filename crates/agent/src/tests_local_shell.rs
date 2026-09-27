use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event, HistoryItem, ProviderKind, SessionId, TokenUsage};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::actor::SessionActor;
use crate::journal::{SessionJournal, journal_path};
use crate::llm::{CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture};
use crate::permission::PermissionGate;
use crate::workspace::Workspace;
use crate::{AgentRuntime, SessionConfig};

#[derive(Default)]
struct RecordingProvider {
    requests: Arc<Mutex<Vec<CompletionRequest>>>,
}

impl Provider for RecordingProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        let requests = Arc::clone(&self.requests);
        Box::pin(async move {
            {
                let mut guard = requests.lock().expect("lock requests");
                guard.push(request);
            }
            let _ = tx.send(ProviderEvent::TextDelta("noted".to_string())).await;
            Ok(())
        })
    }
}

fn base_session_config(workspace: &std::path::Path, sessions: &std::path::Path) -> SessionConfig {
    SessionConfig {
        workspace_root: workspace.to_path_buf(),
        additional_dirs: Vec::new(),
        yolo: false,
        config: Config {
            provider: ProviderKind::OpenaiResponses,
            model: "test-model".to_string(),
            ..Config::default()
        },
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions.to_path_buf()),
        resume_session: None,
        global_instructions_path: Some(sessions.join("missing-global-agents.md")),
    }
}

#[tokio::test]
async fn local_shell_runs_without_approval_streams_persists_injects_context_and_replays_on_resume()
{
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let canonical_ws = std::fs::canonicalize(ws.path()).expect("canonical ws");

    let provider = Arc::new(RecordingProvider::default());
    let mut session = AgentRuntime::start_session_with_provider(
        base_session_config(ws.path(), sessions.path()),
        provider.clone(),
    )
    .await
    .expect("start session");

    let session_id = match session.next_event().await {
        Some(Event::SessionStarted { session_id }) => session_id,
        other => panic!("expected SessionStarted, got {other:?}"),
    };

    // Baseline turn 1 captures the exact system prompt & static 7-tool catalog.
    session
        .send(Command::SubmitPrompt {
            prompt: "baseline".to_string(),
        })
        .await
        .expect("send baseline");
    while let Some(ev) = session.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    // Run local shell command (yolo is false, yet no ApprovalRequested must be emitted).
    session
        .send(Command::RunLocalShell {
            command: "pwd && printf 'hello_local_shell\\n'".to_string(),
        })
        .await
        .expect("send local shell");

    let mut saw_started = false;
    let mut streamed = String::new();
    let mut completed_output = None;
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::ApprovalRequested { .. } => {
                panic!("user-initiated local shell must not trigger approval modal");
            }
            Event::LocalShellStarted { command } => {
                assert_eq!(command, "pwd && printf 'hello_local_shell\\n'");
                saw_started = true;
            }
            Event::LocalShellOutputDelta { delta } => {
                streamed.push_str(&delta);
            }
            Event::LocalShellCompleted {
                command,
                ok,
                output,
            } => {
                assert_eq!(command, "pwd && printf 'hello_local_shell\\n'");
                assert!(ok);
                completed_output = Some(output);
                break;
            }
            _ => {}
        }
    }
    assert!(saw_started);
    assert!(streamed.contains("hello_local_shell"));
    let output = completed_output.expect("local shell completed");
    assert!(output.contains(&canonical_ws.display().to_string()));
    assert!(output.contains("hello_local_shell"));

    // Verify durable persistence in JSONL journal immediately after completion.
    let journal_raw =
        std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("read journal");
    assert!(journal_raw.contains("\"type\":\"local_shell\""));
    assert!(journal_raw.contains("hello_local_shell"));

    // Turn 2 receives the local shell context in messages with identical system prompt & tool catalog.
    session
        .send(Command::SubmitPrompt {
            prompt: "what did I run?".to_string(),
        })
        .await
        .expect("send follow-up");
    while let Some(ev) = session.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    session.shutdown().await.expect("shutdown");

    let reqs = provider.requests.lock().expect("lock requests").clone();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].system_prompt, reqs[1].system_prompt);
    assert_eq!(reqs[0].tools, reqs[1].tools);
    assert_eq!(reqs[1].tools.len(), 11);
    assert!(reqs[1].messages.iter().any(|m| match m {
        Message::User { content } => {
            content.contains("[Local shell command executed by user]")
                && content.contains("hello_local_shell")
        }
        _ => false,
    }));

    // Resume the session and confirm HistoryItem::LocalShell replays and context persists.
    let provider2 = Arc::new(RecordingProvider::default());
    let mut resume_cfg = base_session_config(ws.path(), sessions.path());
    resume_cfg.resume_session = Some(session_id);
    let mut resumed = AgentRuntime::start_session_with_provider(resume_cfg, provider2.clone())
        .await
        .expect("resume session");

    let mut replayed_local_shell = false;
    while let Some(ev) = resumed.next_event().await {
        match ev {
            Event::SessionStarted { .. } => {}
            Event::SessionHistory { items } => {
                replayed_local_shell = items.iter().any(|item| {
                    matches!(
                        item,
                        HistoryItem::LocalShell {
                            ok: true,
                            output,
                            ..
                        } if output.contains("hello_local_shell")
                    )
                });
                break;
            }
            other => panic!("unexpected resume event: {other:?}"),
        }
    }
    assert!(replayed_local_shell);

    resumed
        .send(Command::SubmitPrompt {
            prompt: "after resume".to_string(),
        })
        .await
        .expect("send after resume");
    while let Some(ev) = resumed.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    resumed.shutdown().await.expect("shutdown resumed");

    let resumed_reqs = provider2.requests.lock().expect("lock reqs").clone();
    assert_eq!(resumed_reqs.len(), 1);
    assert!(resumed_reqs[0].messages.iter().any(|m| match m {
        Message::User { content } => {
            content.contains("[Local shell command executed by user]")
                && content.contains("hello_local_shell")
        }
        _ => false,
    }));
}

#[tokio::test]
async fn local_shell_enforces_empty_rejection_output_cap_and_cancellation() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let mut cfg = base_session_config(ws.path(), sessions.path());
    cfg.config.bash_max_output_bytes = 64;

    let provider = Arc::new(RecordingProvider::default());
    let mut session = AgentRuntime::start_session_with_provider(cfg, provider)
        .await
        .expect("start session");
    let _ = session.next_event().await;

    // Empty command is rejected cleanly.
    session
        .send(Command::RunLocalShell {
            command: "   ".to_string(),
        })
        .await
        .expect("send empty");
    assert!(matches!(
        session.next_event().await,
        Some(Event::CommandRejected { reason }) if reason.contains("must not be empty")
    ));

    // Output cap truncates large stdout and scrubs provider API key env vars.
    session
        .send(Command::RunLocalShell {
            command: "printf '%s|%s|%s|' \"${OPENAI_API_KEY:-unset}\" \"${ANTHROPIC_API_KEY:-unset}\" \"${OOPS_API_KEY:-unset}\"; head -c 256 /dev/zero | tr '\\0' 'x'".to_string(),
        })
        .await
        .expect("send bounded cmd");
    let mut capped_output = String::new();
    while let Some(ev) = session.next_event().await {
        if let Event::LocalShellCompleted { ok, output, .. } = ev {
            assert!(ok);
            capped_output = output;
            break;
        }
    }
    assert!(capped_output.contains("unset|unset|unset|"));
    assert!(capped_output.contains("[truncated: omitted"));

    // Cancellation terminates a long-running local shell cleanly.
    session
        .send(Command::RunLocalShell {
            command: "printf 'started\\n'; sleep 30".to_string(),
        })
        .await
        .expect("send sleep");

    let mut cancelled_outcome = None;
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::LocalShellOutputDelta { delta } if delta.contains("started") => {
                session.send(Command::CancelTurn).await.expect("cancel");
            }
            Event::LocalShellCompleted { ok, output, .. } => {
                cancelled_outcome = Some((ok, output));
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        cancelled_outcome,
        Some((false, "command cancelled".to_string()))
    );

    session.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn local_shell_journal_failure_rejects_without_emitting_completed() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let session_id = SessionId::parse("sess-ls-fail").expect("session id");
    let mut journal = SessionJournal::create(
        sessions.path(),
        &session_id,
        ProviderKind::OpenaiResponses,
        "test-model",
        ws.path(),
    )
    .await
    .expect("create journal");
    journal.set_fail_on_local_shell(true);

    let (cmd_tx, cmd_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(16);
    let cancel = CancellationToken::new();

    let actor = SessionActor {
        session_id: session_id.clone(),
        nesting_depth: 0,
        config: base_session_config(ws.path(), sessions.path()),
        system_prompt: Config::default().system_prompt,
        session_context_index: None,
        loaded_instruction_dirs: std::collections::HashSet::new(),
        workspace: Workspace::new(ws.path()).await.expect("workspace"),
        permissions: PermissionGate::new(
            oops_proto::PermissionMode::Default,
            &oops_proto::PermissionRules::default(),
        ),
        provider: Arc::new(RecordingProvider::default()),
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
    cmd_tx
        .send(Command::RunLocalShell {
            command: "echo durable".to_string(),
        })
        .await
        .expect("send");

    let mut saw_completed = false;
    let mut saw_rejected = false;
    while let Some(ev) = event_rx.recv().await {
        match ev {
            Event::LocalShellCompleted { .. } => saw_completed = true,
            Event::CommandRejected { reason } => {
                assert!(reason.contains("failed to persist local shell"));
                saw_rejected = true;
                break;
            }
            _ => {}
        }
    }

    assert!(!saw_completed);
    assert!(saw_rejected);

    cancel.cancel();
    task.await.expect("actor exits cleanly");
}
