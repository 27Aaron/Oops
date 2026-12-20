use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use oops_proto::{ApprovalDecision, Command, Config, Event, JournalEntry, ToolCallId, ToolKind};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{
    CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
};
use crate::{AgentError, AgentRuntime, SessionConfig, journal_path};

struct StepSequenceProvider {
    steps: Mutex<VecDeque<Vec<ProviderEvent>>>,
    seen_requests: Mutex<Vec<CompletionRequest>>,
}

impl StepSequenceProvider {
    fn new(steps: Vec<Vec<ProviderEvent>>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(VecDeque::from(steps)),
            seen_requests: Mutex::new(Vec::new()),
        })
    }
}

impl Provider for StepSequenceProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        self.seen_requests
            .lock()
            .expect("lock requests")
            .push(request);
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

fn call(id: &str, name: &str, args: &str) -> ProviderEvent {
    ProviderEvent::ToolCall(ToolCallRequest {
        id: ToolCallId::parse(id).expect("valid id"),
        name: name.to_string(),
        arguments_json: args.to_string(),
    })
}

fn cfg(workspace: &TempDir, sessions: &TempDir, yolo: bool) -> SessionConfig {
    SessionConfig {
        workspace_root: workspace.path().to_path_buf(),
        yolo,
        config: Config::default(),
        sessions_dir: Some(sessions.path().to_path_buf()),
        resume_session: None,
    }
}

#[tokio::test]
async fn read_auto_executes_with_offset_limit_and_journals_tool_results() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(ws.path().join("notes.txt"), "line1\nline2\nline3\nline4\n").expect("write");

    let provider = StepSequenceProvider::new(vec![
        vec![call(
            "c1",
            "read",
            r#"{"path":"notes.txt","offset":2,"limit":2}"#,
        )],
        vec![ProviderEvent::TextDelta("read done".to_string())],
    ]);

    let mut handle =
        AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, false), provider.clone())
            .await
            .expect("start");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await; // SessionStarted

    handle
        .send(Command::SubmitPrompt {
            prompt: "read notes".to_string(),
        })
        .await
        .expect("send");

    let mut tool_output = None;
    let mut final_text = String::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ApprovalRequested { .. } => panic!("read must not require approval"),
            Event::ToolCallCompleted { ok, output, .. } => {
                assert!(ok);
                tool_output = Some(output);
            }
            Event::TextDelta { delta, .. } => final_text.push_str(&delta),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }

    let output = tool_output.expect("tool output");
    assert!(output.contains("2| line2"));
    assert!(output.contains("3| line3"));
    assert!(output.contains("[truncated: showing lines 2..3 of 4]"));
    assert_eq!(final_text, "read done");

    // Verify tool catalog stayed identical across both model steps.
    let reqs = provider.seen_requests.lock().expect("lock").clone();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].tools, reqs[1].tools);
    assert!(matches!(
        reqs[1].messages.last(),
        Some(Message::Tool { .. })
    ));

    // Verify journal persisted the tool exchange and resumes cleanly.
    let raw = std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    let entries: Vec<JournalEntry> = raw
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid entry"))
        .collect();
    assert!(entries.len() >= 5);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn tiered_approvals_enforce_allow_once_allow_session_deny_and_diff_preview() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(ws.path().join("app.txt"), "hello world\n").expect("write");

    let provider = StepSequenceProvider::new(vec![
        // Step 1: write (will be Denied -> disk untouched)
        vec![call(
            "c-deny",
            "write",
            r#"{"path":"denied.txt","content":"nope\n"}"#,
        )],
        // Step 2: write (AllowOnce -> writes file, does NOT persist session grant)
        vec![call(
            "c-once",
            "write",
            r#"{"path":"once.txt","content":"ok1\n"}"#,
        )],
        // Step 3: write again (must ask again; AllowSession -> persists write grant)
        vec![call(
            "c-sess-1",
            "write",
            r#"{"path":"sess1.txt","content":"ok2\n"}"#,
        )],
        // Step 4: write a third time (must NOT ask approval anymore) + edit (different kind -> MUST ask)
        vec![
            call(
                "c-sess-2",
                "write",
                r#"{"path":"sess2.txt","content":"ok3\n"}"#,
            ),
            call(
                "c-edit",
                "edit",
                r#"{"path":"app.txt","old_text":"world","new_text":"oops"}"#,
            ),
        ],
        // Step 5: final summary
        vec![ProviderEvent::TextDelta("all handled".to_string())],
    ]);

    let mut handle =
        AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, false), provider.clone())
            .await
            .expect("start");
    let _ = handle.next_event().await; // SessionStarted

    handle
        .send(Command::SubmitPrompt {
            prompt: "mutate files".to_string(),
        })
        .await
        .expect("send");

    let mut approval_ids = Vec::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                let id_str = request.tool_call_id.as_str().to_string();
                let diff = request.diff_preview.expect("diff preview required");
                assert!(diff.contains("---") && diff.contains("+++"));
                approval_ids.push(id_str.clone());

                let decision = match id_str.as_str() {
                    "c-deny" => ApprovalDecision::Deny,
                    "c-once" => ApprovalDecision::AllowOnce,
                    "c-sess-1" => ApprovalDecision::AllowSession,
                    "c-edit" => {
                        assert_eq!(request.tool, ToolKind::Edit);
                        assert!(diff.contains("-hello world"));
                        assert!(diff.contains("+hello oops"));
                        ApprovalDecision::AllowOnce
                    }
                    other => panic!("unexpected approval request for {other}"),
                };

                handle
                    .send(Command::ResolveApproval {
                        tool_call_id: request.tool_call_id,
                        decision,
                    })
                    .await
                    .expect("resolve approval");
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }

    assert_eq!(approval_ids, vec!["c-deny", "c-once", "c-sess-1", "c-edit"]);
    assert!(!ws.path().join("denied.txt").exists());
    assert_eq!(
        std::fs::read_to_string(ws.path().join("once.txt")).expect("once"),
        "ok1\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("sess1.txt")).expect("sess1"),
        "ok2\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("sess2.txt")).expect("sess2"),
        "ok3\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("app.txt")).expect("app"),
        "hello oops\n"
    );

    // Static tool catalog must never mutate even after AllowSession changed permissions.
    let reqs = provider.seen_requests.lock().expect("lock").clone();
    assert_eq!(reqs.len(), 5);
    for req in &reqs {
        assert_eq!(req.tools, reqs[0].tools);
    }

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn yolo_mode_bypasses_approval_and_edit_rejects_missing_or_ambiguous_matches() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(ws.path().join("dup.txt"), "foo\nfoo\n").expect("write");

    let provider = StepSequenceProvider::new(vec![
        vec![
            call(
                "c-miss",
                "edit",
                r#"{"path":"dup.txt","old_text":"bar","new_text":"baz"}"#,
            ),
            call(
                "c-ambig",
                "edit",
                r#"{"path":"dup.txt","old_text":"foo","new_text":"baz"}"#,
            ),
            call(
                "c-yolo-write",
                "write",
                r#"{"path":"sub/new.txt","content":"auto\n"}"#,
            ),
        ],
        vec![ProviderEvent::TextDelta("done".to_string())],
    ]);

    let mut handle = AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, true), provider)
        .await
        .expect("start");
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "edit and write".to_string(),
        })
        .await
        .expect("send");

    let mut results = Vec::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ApprovalRequested { .. } => panic!("yolo must bypass approval"),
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

    assert!(!results[0].1 && results[0].2.contains("not found"));
    assert!(!results[1].1 && results[1].2.contains("matched 2 locations"));
    assert!(results[2].1);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("sub/new.txt")).expect("new file"),
        "auto\n"
    );

    handle.shutdown().await.expect("shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn workspace_blocks_path_traversal_and_symlink_escapes_for_read_write_and_edit() {
    use std::os::unix::fs::symlink;

    let outer = TempDir::new().expect("outer");
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let secret_outside = outer.path().join("secret.txt");
    std::fs::write(&secret_outside, "top-secret\n").expect("write outside");

    // Create symlinks inside workspace pointing outside workspace.
    symlink(&secret_outside, ws.path().join("link-file.txt")).expect("symlink file");
    symlink(outer.path(), ws.path().join("link-dir")).expect("symlink dir");
    symlink(
        outer.path().join("dangling.txt"),
        ws.path().join("dangling-link"),
    )
    .expect("dangling symlink");

    let provider = StepSequenceProvider::new(vec![
        vec![
            call("r-trav", "read", r#"{"path":"../escape.txt"}"#),
            call("r-sym", "read", r#"{"path":"link-file.txt"}"#),
            call(
                "w-trav",
                "write",
                r#"{"path":"../outside.txt","content":"pwn"}"#,
            ),
            call(
                "w-sym-file",
                "write",
                r#"{"path":"link-file.txt","content":"pwn"}"#,
            ),
            call(
                "w-sym-dir",
                "write",
                r#"{"path":"link-dir/new.txt","content":"pwn"}"#,
            ),
            call(
                "w-dangling",
                "write",
                r#"{"path":"dangling-link","content":"pwn"}"#,
            ),
            call(
                "e-sym",
                "edit",
                r#"{"path":"link-file.txt","old_text":"top","new_text":"pwn"}"#,
            ),
        ],
        vec![ProviderEvent::TextDelta("blocked".to_string())],
    ]);

    // Even under --yolo, workspace boundaries must strictly reject all escapes.
    let mut handle = AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, true), provider)
        .await
        .expect("start");
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "try escapes".to_string(),
        })
        .await
        .expect("send");

    let mut outcomes = Vec::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ToolCallCompleted {
                tool_call_id,
                ok,
                output,
                ..
            } => outcomes.push((tool_call_id.as_str().to_string(), ok, output)),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }

    assert_eq!(outcomes.len(), 7);
    for (id, ok, output) in &outcomes {
        assert!(
            !ok,
            "escape attempt `{id}` unexpectedly succeeded: {output}"
        );
    }

    // Outside files must remain completely untouched.
    assert_eq!(
        std::fs::read_to_string(&secret_outside).expect("outside intact"),
        "top-secret\n"
    );
    assert!(!outer.path().join("new.txt").exists());
    assert!(!outer.path().join("dangling.txt").exists());

    handle.shutdown().await.expect("shutdown");
}
