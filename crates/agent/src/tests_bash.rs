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

fn cfg(workspace: &TempDir, sessions: &TempDir, yolo: bool, mut config: Config) -> SessionConfig {
    if yolo {
        config.permission_mode = oops_proto::PermissionMode::Bypass;
    }
    SessionConfig {
        workspace_root: workspace.path().to_path_buf(),
        additional_dirs: Vec::new(),
        config,
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions.path().to_path_buf()),
        resume_session: None,
        global_instructions_path: None,
    }
}

#[cfg(unix)]
fn read_required_pid(path: &std::path::Path) -> rustix::process::Pid {
    let raw = std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("expected pid file `{}` to exist: {err}", path.display()));
    let pid: i32 = raw
        .trim()
        .parse()
        .unwrap_or_else(|err| panic!("invalid pid `{raw}` in `{}`: {err}", path.display()));
    rustix::process::Pid::from_raw(pid)
        .unwrap_or_else(|| panic!("pid in `{}` must be non-zero", path.display()))
}

#[cfg(unix)]
async fn assert_process_terminated(pid: rustix::process::Pid, label: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if rustix::process::test_kill_process(pid).is_err() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{label} (pid {}) should have been terminated",
            pid.as_raw_nonzero()
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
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
                let expected_cmd = match id_str.as_str() {
                    "b-deny" => "echo nope > denied.txt",
                    "b-pwd" => "pwd",
                    "b-fail" => "echo err >&2; exit 42",
                    other => panic!("unexpected bash approval for {other}"),
                };
                assert_eq!(request.command.as_deref(), Some(expected_cmd));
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
                r#"{"command":"sleep 30 & pid=$!; printf '%s\\n' \"$pid\" > child.pid.tmp && mv child.pid.tmp child.pid; wait","timeout_ms":300}"#,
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
    assert!(results[1].2.contains("timed out after 300ms"));

    #[cfg(unix)]
    {
        let child_pid = read_required_pid(&ws.path().join("child.pid"));
        assert_process_terminated(child_pid, "grandchild process on timeout").await;
    }

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancel_turn_terminates_running_bash_command_and_journals_failure() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let provider = StepSequenceProvider::new(vec![vec![bash_call(
        "b-cancel",
        r#"{"command":"sleep 30 & pid=$!; printf '%s\\n' \"$pid\" > cancel.pid.tmp && mv cancel.pid.tmp cancel.pid; echo CANCEL_READY; wait"}"#,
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
    let mut live_buf = String::new();
    let ready = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(ev) = handle.next_event().await {
            match ev {
                Event::TurnStarted { turn_id: tid } => turn_id = Some(tid),
                Event::ToolCallStarted {
                    tool: ToolKind::Bash,
                    ..
                } => {}
                Event::ToolOutputDelta { delta, .. } => {
                    live_buf.push_str(&delta);
                    if live_buf.contains("CANCEL_READY") {
                        return true;
                    }
                }
                other => panic!("unexpected event before bash ready: {other:?}"),
            }
        }
        false
    })
    .await;
    assert_eq!(ready, Ok(true), "bash did not signal readiness");
    let turn_id = turn_id.expect("turn id");

    #[cfg(unix)]
    let cancel_pid = {
        let pid = read_required_pid(&ws.path().join("cancel.pid"));
        assert!(
            rustix::process::test_kill_process(pid).is_ok(),
            "grandchild must be alive before cancel"
        );
        pid
    };

    handle.send(Command::CancelTurn).await.expect("cancel turn");

    let mut saw_tool_cancelled = false;
    let mut saw_turn_failed = false;
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ToolOutputDelta { .. } => {}
            Event::ToolCallCompleted { ok, output, .. } => {
                assert!(!ok);
                assert!(output.contains("cancelled"));
                saw_tool_cancelled = true;
            }
            Event::TurnFailed {
                turn_id: fid,
                kind,
                reason,
            } => {
                assert_eq!(fid, turn_id);
                assert_eq!(kind, oops_proto::TurnFailureKind::Cancelled);
                assert_eq!(reason, "turn cancelled");
                saw_turn_failed = true;
                break;
            }
            other => panic!("unexpected event after cancel: {other:?}"),
        }
    }
    assert!(saw_tool_cancelled && saw_turn_failed);

    #[cfg(unix)]
    assert_process_terminated(cancel_pid, "grandchild process on cancel").await;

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
            r#"{"command":"echo before-bg; sleep 30 & pid=$!; printf '%s\\n' \"$pid\" > bg.pid.tmp && mv bg.pid.tmp bg.pid","timeout_ms":300}"#,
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
    assert!(output.contains("timed out after 300ms"));
    assert!(output.contains("before-bg"));

    #[cfg(unix)]
    {
        let bg_pid = read_required_pid(&ws.path().join("bg.pid"));
        assert_process_terminated(bg_pid, "background child on timeout").await;
    }

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancel_turn_unblocks_when_background_child_keeps_stdio_open() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let provider = StepSequenceProvider::new(vec![vec![bash_call(
        "b-bg-cancel",
        r#"{"command":"printf '%s\\n' \"$$\" > shell.pid.tmp && mv shell.pid.tmp shell.pid; sleep 30 & pid=$!; printf '%s\\n' \"$pid\" > bg-cancel.pid.tmp && mv bg-cancel.pid.tmp bg-cancel.pid; echo BG_CANCEL_READY"}"#,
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

    let mut live_buf = String::new();
    let ready = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(ev) = handle.next_event().await {
            if let Event::ToolOutputDelta { delta, .. } = ev {
                live_buf.push_str(&delta);
                if live_buf.contains("BG_CANCEL_READY") {
                    return true;
                }
            }
        }
        false
    })
    .await;
    assert_eq!(ready, Ok(true), "background command did not signal ready");

    #[cfg(unix)]
    let bg_pid = {
        let shell_pid = read_required_pid(&ws.path().join("shell.pid"));
        // Waiting until the shell pid disappears proves child.wait() reaped bash and execute() is in drain_pipes.
        assert_process_terminated(shell_pid, "exited bash shell").await;
        let bg_pid = read_required_pid(&ws.path().join("bg-cancel.pid"));
        assert!(
            rustix::process::test_kill_process(bg_pid).is_ok(),
            "background child holding stdio must still be alive before cancel"
        );
        bg_pid
    };

    handle.send(Command::CancelTurn).await.expect("cancel");

    let mut saw_tool_cancelled = false;
    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(ev) = handle.next_event().await {
            match ev {
                Event::ToolCallCompleted { ok, output, .. } => {
                    assert!(!ok);
                    assert!(output.contains("cancelled"));
                    saw_tool_cancelled = true;
                }
                Event::TurnFailed { reason, .. } => {
                    assert_eq!(reason, "turn cancelled");
                    return true;
                }
                _ => {}
            }
        }
        false
    })
    .await;
    assert_eq!(cancelled, Ok(true));
    assert!(saw_tool_cancelled);

    #[cfg(unix)]
    assert_process_terminated(bg_pid, "background child on pipe-drain cancel").await;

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

#[tokio::test]
async fn bash_does_not_expose_provider_api_key_env_vars() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let provider = StepSequenceProvider::new(vec![
        vec![bash_call(
            "b-env",
            r#"{"command":"printf '%s|%s|%s' \"${OPENAI_API_KEY:-<unset>}\" \"${ANTHROPIC_API_KEY:-<unset>}\" \"${OOPS_API_KEY:-<unset>}\""}"#,
        )],
        vec![ProviderEvent::TextDelta("done".to_string())],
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
            prompt: "check env".to_string(),
        })
        .await
        .expect("send");

    let mut output = None;
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ToolCallCompleted {
                ok, output: out, ..
            } => {
                assert!(ok);
                output = Some(out);
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");

    let out = output.expect("bash output");
    assert!(
        out.contains("<unset>|<unset>|<unset>"),
        "unexpected env: {out}"
    );
}

#[tokio::test]
async fn bash_clamps_extreme_default_timeout_without_panicking() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let config = Config {
        bash_timeout_secs: u64::MAX,
        ..Config::default()
    };

    let provider = StepSequenceProvider::new(vec![
        vec![bash_call(
            "b-max-timeout",
            r#"{"command":"echo clamped-ok"}"#,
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
            prompt: "extreme timeout".to_string(),
        })
        .await
        .expect("send");

    let mut output = None;
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ToolCallCompleted {
                ok, output: out, ..
            } => {
                assert!(ok);
                output = Some(out);
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");

    assert!(output.expect("bash output").contains("clamped-ok"));
}

#[tokio::test]
async fn bash_approval_request_carries_full_untruncated_multiline_command() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let full_command = concat!(
        "set -euo pipefail\n",
        "printf 'step-1-padding-0123456789-abcdefghijklmnopqrstuvwxyz-0123456789\\n'\n",
        "\tif true; then\n",
        "\t\techo 'hidden-payload-check-beyond-char-77-FINAL_TAIL_MARKER' > should_not_exist.txt\n",
        "\tfi"
    );
    assert!(full_command.len() > 100);

    let args = serde_json::json!({ "command": full_command }).to_string();
    let provider = StepSequenceProvider::new(vec![
        vec![bash_call("b-long-multiline", &args)],
        vec![ProviderEvent::TextDelta("denied".to_string())],
    ]);

    let mut handle = AgentRuntime::start_session_with_provider(
        cfg(&ws, &sessions, false, Config::default()),
        provider,
    )
    .await
    .expect("start");
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "run long multiline script".to_string(),
        })
        .await
        .expect("send");

    let mut observed_request = None;
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                observed_request = Some(request.clone());
                handle
                    .send(Command::ResolveApproval {
                        tool_call_id: request.tool_call_id,
                        decision: ApprovalDecision::Deny,
                        feedback: None,
                    })
                    .await
                    .expect("deny");
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");

    let req = observed_request.expect("expected bash approval request");
    assert_eq!(req.tool, ToolKind::Bash);
    assert!(req.diff_preview.is_none());
    assert!(req.summary.ends_with("..."));
    assert!(!req.summary.contains("FINAL_TAIL_MARKER"));
    assert_eq!(req.command.as_deref(), Some(full_command));
    assert!(!ws.path().join("should_not_exist.txt").exists());
}
