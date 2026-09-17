use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use oops_proto::{
    ApprovalDecision, Command, Config, Event, JournalEntry, JournalPayload, ToolCallId, ToolKind,
};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Provider, ProviderEvent, ProviderFuture, ToolCallRequest};
use crate::{AgentError, AgentRuntime, SessionConfig, journal_path};

struct StepSequenceProvider {
    steps: Mutex<VecDeque<Vec<ProviderEvent>>>,
}

impl StepSequenceProvider {
    fn new(steps: Vec<Vec<ProviderEvent>>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(VecDeque::from(steps)),
        })
    }
}

impl Provider for StepSequenceProvider {
    fn stream_completion<'a>(
        &'a self,
        _request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        let next = self
            .steps
            .lock()
            .expect("lock steps")
            .pop_front()
            .unwrap_or_default();
        Box::pin(async move {
            for event in next {
                if tx.send(event).await.is_err() {
                    break;
                }
            }
            Ok::<(), AgentError>(())
        })
    }
}

fn bash_call(id: &str, args: &str) -> ProviderEvent {
    ProviderEvent::ToolCall(ToolCallRequest {
        id: ToolCallId::parse(id).expect("valid id"),
        name: "bash".to_string(),
        arguments_json: args.to_string(),
    })
}

fn cfg(workspace: &TempDir, sessions: &TempDir, yolo: bool, config: Config) -> SessionConfig {
    SessionConfig {
        workspace_root: workspace.path().to_path_buf(),
        yolo,
        config,
        sessions_dir: Some(sessions.path().to_path_buf()),
        resume_session: None,
        global_instructions_path: None,
    }
}

#[tokio::test]
async fn bash_runs_in_workspace_root_handles_exit_codes_and_respects_approvals() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let canonical_ws = std::fs::canonicalize(ws.path()).expect("canonical ws");

    let provider = StepSequenceProvider::new(vec![
        vec![bash_call(
            "b-deny",
            r#"{"command":"echo nope > denied.txt"}"#,
        )],
        vec![bash_call("b-pwd", r#"{"command":"pwd"}"#)],
        vec![
            bash_call("b-fail", r#"{"command":"echo err >&2; exit 42"}"#),
            bash_call("b-auto", r#"{"command":"echo second-ok"}"#),
        ],
        vec![ProviderEvent::TextDelta("bash complete".to_string())],
    ]);

    let mut handle = AgentRuntime::start_session_with_provider(
        cfg(&ws, &sessions, false, Config::default()),
        provider,
    )
    .await
    .expect("start");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "run commands".to_string(),
        })
        .await
        .expect("send");

    let mut approval_ids = Vec::new();
    let mut results = Vec::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                assert_eq!(request.tool, ToolKind::Bash);
                assert!(request.diff_preview.is_none());
                let id_str = request.tool_call_id.as_str().to_string();
                approval_ids.push(id_str.clone());
                let decision = match id_str.as_str() {
                    "b-deny" => ApprovalDecision::Deny,
                    "b-pwd" => ApprovalDecision::AllowOnce,
                    "b-fail" => ApprovalDecision::AllowSession,
                    other => panic!("unexpected bash approval for {other}"),
                };
                handle
                    .send(Command::ResolveApproval {
                        tool_call_id: request.tool_call_id,
                        decision,
                        feedback: None,
                    })
                    .await
                    .expect("resolve");
            }
            Event::ToolCallCompleted {
                tool_call_id,
                ok,
                output,
                ..
            } => results.push((tool_call_id.as_str().to_string(), ok, output)),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }

    assert_eq!(approval_ids, vec!["b-deny", "b-pwd", "b-fail"]);
    assert!(!ws.path().join("denied.txt").exists());
    assert!(!results[0].1 && results[0].2.contains("denied"));
    assert!(
        results[1].1
            && results[1]
                .2
                .contains(&canonical_ws.to_string_lossy().into_owned())
    );
    assert!(
        !results[2].1 && results[2].2.contains("exit_code: 42") && results[2].2.contains("err")
    );
    assert!(results[3].1 && results[3].2.contains("second-ok"));

    let raw = std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    let entries: Vec<JournalEntry> = raw
        .lines()
        .map(|l| serde_json::from_str(l).expect("entry"))
        .collect();
    let bash_results = entries
        .iter()
        .filter(|e| matches!(&e.payload, JournalPayload::ToolResult { tool_name, .. } if tool_name == "bash"))
        .count();
    assert_eq!(bash_results, 4);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn bash_enforces_output_truncation_and_timeout_with_process_tree_cleanup() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let config = Config {
        bash_max_output_bytes: 64,
        ..Config::default()
    };

    let provider = StepSequenceProvider::new(vec![
        vec![
            bash_call(
                "b-trunc",
                r#"{"command":"for i in $(seq 1 400); do printf '0123456789'; done"}"#,
            ),
            bash_call(
                "b-timeout",
                r#"{"command":"sleep 30 & echo $! > child.pid; wait","timeout_ms":150}"#,
            ),
        ],
        vec![ProviderEvent::TextDelta("done".to_string())],
    ]);

    let mut handle =
        AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, true, config), provider)
            .await
            .expect("start");
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "limits".to_string(),
        })
        .await
        .expect("send");

    let mut results = Vec::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ToolCallCompleted {
                tool_call_id,
                ok,
                output,
                ..
            } => results.push((tool_call_id.as_str().to_string(), ok, output)),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }

    assert!(results[0].1);
    assert!(results[0].2.contains("[truncated: omitted"));
    assert!(results[0].2.len() < 512);

    assert!(!results[1].1);
    assert!(results[1].2.contains("timed out after 150ms"));

    #[cfg(unix)]
    if let Ok(pid_str) = std::fs::read_to_string(ws.path().join("child.pid"))
        && let Ok(pid) = pid_str.trim().parse::<i32>()
        && let Some(raw_pid) = rustix::process::Pid::from_raw(pid)
    {
        assert!(
            rustix::process::test_kill_process(raw_pid).is_err(),
            "grandchild process {pid} should have been terminated on timeout"
        );
    }

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancel_turn_terminates_running_bash_command_and_journals_failure() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let provider = StepSequenceProvider::new(vec![vec![bash_call(
        "b-cancel",
        r#"{"command":"sleep 30 & echo $! > cancel.pid; wait"}"#,
    )]]);

    let mut handle = AgentRuntime::start_session_with_provider(
        cfg(&ws, &sessions, true, Config::default()),
        provider,
    )
    .await
    .expect("start");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "long bash".to_string(),
        })
        .await
        .expect("send");

    let mut turn_id = None;
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::TurnStarted { turn_id: tid } => turn_id = Some(tid),
            Event::ToolCallStarted {
                tool: ToolKind::Bash,
                ..
            } => break,
            other => panic!("unexpected event before bash start: {other:?}"),
        }
    }
    let turn_id = turn_id.expect("turn id");

    handle.send(Command::CancelTurn).await.expect("cancel turn");

    let mut saw_tool_cancelled = false;
    let mut saw_turn_failed = false;
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ToolCallCompleted { ok, output, .. } => {
                assert!(!ok);
                assert!(output.contains("cancelled"));
                saw_tool_cancelled = true;
            }
            Event::TurnFailed {
                turn_id: fid,
                reason,
            } => {
                assert_eq!(fid, turn_id);
                assert_eq!(reason, "turn cancelled");
                saw_turn_failed = true;
                break;
            }
            other => panic!("unexpected event after cancel: {other:?}"),
        }
    }
    assert!(saw_tool_cancelled && saw_turn_failed);

    let raw = std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    let entries: Vec<JournalEntry> = raw
        .lines()
        .map(|l| serde_json::from_str(l).expect("entry"))
        .collect();
    assert!(matches!(
        entries.last().map(|e| &e.payload),
        Some(JournalPayload::TurnFailed { reason, .. }) if reason == "turn cancelled"
    ));

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn bash_does_not_hang_when_background_child_keeps_stdio_open() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let provider = StepSequenceProvider::new(vec![
        vec![bash_call(
            "b-bg-timeout",
            r#"{"command":"echo before-bg; sleep 30 & echo $! > bg.pid","timeout_ms":150}"#,
        )],
        vec![ProviderEvent::TextDelta("recovered".to_string())],
    ]);

    let mut handle = AgentRuntime::start_session_with_provider(
        cfg(&ws, &sessions, true, Config::default()),
        provider,
    )
    .await
    .expect("start");
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "bg stdio".to_string(),
        })
        .await
        .expect("send");

    let mut outcome = None;
    let completion = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(ev) = handle.next_event().await {
            match ev {
                Event::ToolCallCompleted { ok, output, .. } => outcome = Some((ok, output)),
                Event::TurnCompleted { .. } => break,
                Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
                _ => {}
            }
        }
    })
    .await;
    assert!(
        completion.is_ok(),
        "bash should not hang when background child holds stdio open"
    );

    let (ok, output) = outcome.expect("tool outcome");
    assert!(!ok);
    assert!(output.contains("timed out after 150ms"));
    assert!(output.contains("before-bg"));

    #[cfg(unix)]
    if let Ok(pid_str) = std::fs::read_to_string(ws.path().join("bg.pid"))
        && let Ok(pid) = pid_str.trim().parse::<i32>()
        && let Some(raw_pid) = rustix::process::Pid::from_raw(pid)
    {
        assert!(
            rustix::process::test_kill_process(raw_pid).is_err(),
            "background child {pid} should have been terminated"
        );
    }

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancel_turn_unblocks_when_background_child_keeps_stdio_open() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let provider = StepSequenceProvider::new(vec![vec![bash_call(
        "b-bg-cancel",
        r#"{"command":"sleep 30 & echo $! > bg-cancel.pid"}"#,
    )]]);

    let mut handle = AgentRuntime::start_session_with_provider(
        cfg(&ws, &sessions, true, Config::default()),
        provider,
    )
    .await
    .expect("start");
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "bg cancel".to_string(),
        })
        .await
        .expect("send");

    while let Some(ev) = handle.next_event().await {
        if matches!(
            ev,
            Event::ToolCallStarted {
                tool: ToolKind::Bash,
                ..
            }
        ) {
            break;
        }
    }

    handle.send(Command::CancelTurn).await.expect("cancel");

    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(ev) = handle.next_event().await {
            if matches!(ev, Event::TurnFailed { .. }) {
                return true;
            }
        }
        false
    })
    .await;
    assert_eq!(cancelled, Ok(true));

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn bash_streams_live_output_deltas_and_persists_single_tool_result_in_journal() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let provider = StepSequenceProvider::new(vec![
        vec![bash_call(
            "b-stream",
            r#"{"command":"printf 'alpha-line\\n'; sleep 0.05; printf 'beta-line\\n' >&2"}"#,
        )],
        vec![ProviderEvent::TextDelta("streamed".to_string())],
    ]);

    let mut handle = AgentRuntime::start_session_with_provider(
        cfg(&ws, &sessions, true, Config::default()),
        provider,
    )
    .await
    .expect("start");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "stream bash".to_string(),
        })
        .await
        .expect("send");

    let mut live_chunks = String::new();
    let mut saw_delta_before_completed = false;
    let mut completed_output = None;

    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ToolOutputDelta { delta, .. } => {
                if completed_output.is_none() {
                    saw_delta_before_completed = true;
                }
                live_chunks.push_str(&delta);
            }
            Event::ToolCallCompleted { ok, output, .. } => {
                assert!(ok);
                completed_output = Some(output);
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");

    assert!(saw_delta_before_completed);
    assert!(live_chunks.contains("alpha-line"));
    assert!(live_chunks.contains("beta-line"));
    let final_out = completed_output.expect("completed output");
    assert!(final_out.contains("alpha-line"));
    assert!(final_out.contains("beta-line"));

    let raw = std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    let tool_result_count = raw
        .lines()
        .filter(|line| line.contains("\"type\":\"tool_result\""))
        .count();
    assert_eq!(tool_result_count, 1);
}

#[tokio::test]
async fn bash_streams_live_deltas_past_max_output_bytes_while_capping_result() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let config = Config {
        bash_max_output_bytes: 32,
        ..Config::default()
    };

    let provider = StepSequenceProvider::new(vec![
        vec![bash_call(
            "b-past-cap",
            r#"{"command":"printf '%080d\\n' 0; printf 'tail-你好-marker\\n'"}"#,
        )],
        vec![ProviderEvent::TextDelta("done".to_string())],
    ]);

    let mut handle =
        AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, true, config), provider)
            .await
            .expect("start");
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "stream past cap".to_string(),
        })
        .await
        .expect("send");

    let mut live_chunks = String::new();
    let mut completed_output = None;
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ToolOutputDelta { delta, .. } => live_chunks.push_str(&delta),
            Event::ToolCallCompleted { ok, output, .. } => {
                assert!(ok);
                completed_output = Some(output);
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");

    assert!(
        live_chunks.contains("tail-你好-marker"),
        "expected live deltas past bash_max_output_bytes, got: {live_chunks:?}"
    );
    let final_out = completed_output.expect("completed output");
    assert!(final_out.contains("[truncated: omitted"));
    assert!(!final_out.contains("tail-你好-marker"));
}
