use std::sync::{Arc, Mutex};
use std::time::Duration;

use oops_proto::{Command, Config, Event, ToolCallId};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Provider, ProviderEvent, ProviderFuture, ToolCallRequest};
use crate::{AgentRuntime, SessionConfig};

struct BgScriptedProvider {
    steps: Mutex<Vec<Vec<ProviderEvent>>>,
}

impl BgScriptedProvider {
    fn new(steps: Vec<Vec<ProviderEvent>>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps),
        })
    }
}

impl Provider for BgScriptedProvider {
    fn stream_completion<'a>(
        &'a self,
        _request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        let next = {
            let mut guard = self.steps.lock().expect("lock");
            if guard.is_empty() {
                vec![ProviderEvent::TextDelta("done".to_string())]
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

#[tokio::test]
async fn background_bash_starts_runs_parallel_reads_output_and_kills_cleanly() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(ws.path().join("note.txt"), "parallel work ok\n").expect("seed note");

    let provider = BgScriptedProvider::new(vec![
        // Turn 1 step 1: start background task + read workspace file in parallel
        vec![
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-bg-start").expect("id"),
                name: "bash".to_string(),
                arguments_json:
                    r#"{"command":"printf 'bg_line_1\\n'; sleep 30","run_in_background":true}"#
                        .to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-read-note").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"note.txt"}"#.to_string(),
            }),
        ],
        vec![ProviderEvent::TextDelta("started bg".to_string())],
        // Turn 2: read incremental output and kill bg-1
        vec![
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-bg-out").expect("id"),
                name: "bash".to_string(),
                arguments_json: r#"{"task_action":"output","task_id":"bg-1"}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-bg-kill").expect("id"),
                name: "bash".to_string(),
                arguments_json: r#"{"task_action":"kill","task_id":"bg-1"}"#.to_string(),
            }),
        ],
        vec![ProviderEvent::TextDelta("killed bg".to_string())],
    ]);

    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            config: Config {
                permission_mode: oops_proto::PermissionMode::Bypass,
                ..Config::default()
            },
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(sessions.path().join("missing.md")),
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");
    let _ = session.next_event().await;

    // Turn 1
    session
        .send(Command::SubmitPrompt {
            prompt: "start bg and read".to_string(),
        })
        .await
        .expect("send turn 1");
    let mut saw_bg_id = false;
    let mut saw_note = false;
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::ToolCallCompleted {
                tool_call_id,
                ok,
                output,
                ..
            } => {
                if tool_call_id.as_str() == "call-bg-start" {
                    assert!(ok, "bg start failed: {output}");
                    assert!(output.contains("bg-1"), "got: {output}");
                    saw_bg_id = true;
                } else if tool_call_id.as_str() == "call-read-note" {
                    assert!(ok);
                    assert!(output.contains("parallel work ok"));
                    saw_note = true;
                }
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("turn 1 failed: {reason}"),
            _ => {}
        }
    }
    assert!(saw_bg_id && saw_note);

    // Give the background printf a moment to flush to pipe.
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Turn 2: read output and kill bg-1
    session
        .send(Command::SubmitPrompt {
            prompt: "check and kill bg-1".to_string(),
        })
        .await
        .expect("send turn 2");
    let mut saw_output = false;
    let mut saw_killed = false;
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::ToolCallCompleted {
                tool_call_id,
                ok,
                output,
                ..
            } => {
                if tool_call_id.as_str() == "call-bg-out" {
                    assert!(ok, "bg out failed: {output}");
                    assert!(output.contains("bg_line_1"), "got: {output}");
                    saw_output = true;
                } else if tool_call_id.as_str() == "call-bg-kill" {
                    assert!(ok, "bg kill failed: {output}");
                    assert!(
                        output.contains("terminated background task `bg-1`"),
                        "got: {output}"
                    );
                    saw_killed = true;
                }
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("turn 2 failed: {reason}"),
            _ => {}
        }
    }
    assert!(saw_output && saw_killed);
    session.shutdown().await.expect("shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn session_shutdown_terminates_background_process_group_leaving_no_orphans() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let pid_file = ws.path().join("child.pid");

    let cmd_str = format!("sleep 60 & echo $! > {}; wait", pid_file.display());
    let args_json = serde_json::json!({
        "command": cmd_str,
        "run_in_background": true
    })
    .to_string();

    let provider = BgScriptedProvider::new(vec![
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call-bg-orphan").expect("id"),
            name: "bash".to_string(),
            arguments_json: args_json,
        })],
        vec![ProviderEvent::TextDelta("running".to_string())],
    ]);

    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            config: Config {
                permission_mode: oops_proto::PermissionMode::Bypass,
                ..Config::default()
            },
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(sessions.path().join("missing.md")),
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");
    let _ = session.next_event().await;

    session
        .send(Command::SubmitPrompt {
            prompt: "spawn child".to_string(),
        })
        .await
        .expect("send");
    while let Some(ev) = session.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    // Wait briefly until child.pid is written.
    let mut pid_raw = String::new();
    for _ in 0..30 {
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && !text.trim().is_empty()
        {
            pid_raw = text.trim().to_string();
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let child_pid: i32 = pid_raw.parse().expect("valid child pid");

    // Shut down session -> must kill the entire background process group!
    session.shutdown().await.expect("shutdown");

    // Verify grandchild `sleep 60` is dead (no orphan process).
    let mut still_alive = true;
    for _ in 0..20 {
        let status = std::process::Command::new("kill")
            .args(["-0", &child_pid.to_string()])
            .status()
            .expect("run kill -0");
        if !status.success() {
            still_alive = false;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !still_alive,
        "background grandchild pid {child_pid} survived session shutdown!"
    );
}

#[tokio::test]
async fn more_than_sixteen_completed_bg_tasks_mid_turn_do_not_deadlock_kill_or_shutdown() {
    use tokio::sync::Notify;

    struct HoldAfterSeventeenProvider {
        steps: Mutex<Vec<Vec<ProviderEvent>>>,
        hold: Arc<Notify>,
    }

    impl Provider for HoldAfterSeventeenProvider {
        fn stream_completion<'a>(
            &'a self,
            _request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let maybe_events = {
                let mut g = self.steps.lock().expect("lock");
                if g.is_empty() {
                    None
                } else {
                    Some(g.remove(0))
                }
            };
            let hold = Arc::clone(&self.hold);
            Box::pin(async move {
                match maybe_events {
                    Some(events) => {
                        for ev in events {
                            let _ = tx.send(ev).await;
                        }
                        Ok(())
                    }
                    None => {
                        tokio::select! {
                            () = cancel.cancelled() => Ok(()),
                            () = hold.notified() => {
                                let _ = tx.send(ProviderEvent::TextDelta("done".to_string())).await;
                                Ok(())
                            }
                        }
                    }
                }
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let mut steps = Vec::new();
    for i in 1..=17 {
        steps.push(vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse(format!("bg-spawn-{i}")).expect("id"),
            name: "bash".to_string(),
            arguments_json: r#"{"command":"true","run_in_background":true}"#.to_string(),
        })]);
    }
    // Also exercise mid-turn `kill` on the 17th task while the 16-slot channel is full.
    steps.push(vec![ProviderEvent::ToolCall(ToolCallRequest {
        id: ToolCallId::parse("bg-kill-17").expect("id"),
        name: "bash".to_string(),
        arguments_json: r#"{"task_action":"kill","task_id":"bg-17"}"#.to_string(),
    })]);
    let provider = Arc::new(HoldAfterSeventeenProvider {
        steps: Mutex::new(steps),
        hold: Arc::new(Notify::new()),
    });

    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            config: Config {
                permission_mode: oops_proto::PermissionMode::Bypass,
                ..Config::default()
            },
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(sessions.path().join("missing.md")),
        },
        provider,
    )
    .await
    .expect("start");
    let _ = session.next_event().await;

    session
        .send(Command::SubmitPrompt {
            prompt: "spawn 17".to_string(),
        })
        .await
        .expect("send");

    // Wait for all 17 spawns plus the mid-turn kill of bg-17 to complete without deadlocking.
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(ev) = session.next_event().await {
            if matches!(
                ev,
                Event::ToolCallCompleted { ref tool_call_id, .. } if tool_call_id.as_str() == "bg-kill-17"
            ) {
                break;
            }
        }
    })
    .await
    .expect("mid-turn kill on 17th background task must not deadlock");

    tokio::time::timeout(Duration::from_secs(5), session.shutdown())
        .await
        .expect("mid-turn shutdown after 17 completed bg tasks must not deadlock")
        .expect("shutdown");
}
