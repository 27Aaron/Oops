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
    let mut config = Config::default();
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
    let _ = handle.next_event().await;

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

    let reqs = provider.seen_requests.lock().expect("lock").clone();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].tools, reqs[1].tools);
    assert!(matches!(
        reqs[1].messages.last(),
        Some(Message::Tool { .. })
    ));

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
        vec![call(
            "c-deny",
            "write",
            r#"{"path":"denied.txt","content":"nope\n"}"#,
        )],
        vec![call(
            "c-once",
            "write",
            r#"{"path":"once.txt","content":"ok1\n"}"#,
        )],
        vec![call(
            "c-sess-1",
            "write",
            r#"{"path":"sess1.txt","content":"ok2\n"}"#,
        )],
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
        vec![ProviderEvent::TextDelta("all handled".to_string())],
    ]);

    let mut handle =
        AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, false), provider.clone())
            .await
            .expect("start");
    let _ = handle.next_event().await;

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
                        feedback: None,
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
    std::fs::write(ws.path().join("overlap.txt"), "foo\nfoo\nfoo").expect("write overlap");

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
                "c-overlap",
                "edit",
                r#"{"path":"overlap.txt","old_text":"foo\nfoo","new_text":"baz"}"#,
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
    assert!(!results[2].1 && results[2].2.contains("matched 2 locations"));
    assert_eq!(
        std::fs::read_to_string(ws.path().join("overlap.txt")).expect("overlap untouched"),
        "foo\nfoo\nfoo"
    );
    assert!(results[3].1);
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

    assert_eq!(
        std::fs::read_to_string(&secret_outside).expect("outside intact"),
        "top-secret\n"
    );
    assert!(!outer.path().join("new.txt").exists());
    assert!(!outer.path().join("dangling.txt").exists());

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn read_oversized_single_line_write_binary_edit_limit_and_unknown_tool() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    std::fs::write(ws.path().join("minified.js"), "a".repeat(80 * 1024)).expect("write minified");
    std::fs::write(ws.path().join("blob.bin"), [0xff, 0xfe, 0x00, 0x80]).expect("write binary");
    std::fs::write(ws.path().join("huge.txt"), vec![b'x'; 1024 * 1024 + 16]).expect("write huge");

    let provider = StepSequenceProvider::new(vec![
        vec![
            call("r-long", "read", r#"{"path":"minified.js"}"#),
            call(
                "w-bin",
                "write",
                r#"{"path":"blob.bin","content":"plain text now\n"}"#,
            ),
            call(
                "e-huge",
                "edit",
                r#"{"path":"huge.txt","old_text":"x","new_text":"y"}"#,
            ),
            call("u-unknown", "nonexistent_tool", r#"{}"#),
        ],
        vec![ProviderEvent::TextDelta("checked".to_string())],
    ]);

    let mut handle = AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, true), provider)
        .await
        .expect("start");
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "edge cases".to_string(),
        })
        .await
        .expect("send");

    let mut results = Vec::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ToolCallCompleted {
                tool_call_id,
                tool,
                ok,
                output,
                ..
            } => results.push((tool_call_id.as_str().to_string(), tool, ok, output)),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }

    assert_eq!(results.len(), 4);
    assert!(results[0].2);
    assert!(results[0].3.contains("1| aaaa"));
    assert!(
        results[0]
            .3
            .contains("[truncated: showing lines 1..1 of 1]")
    );

    assert!(results[1].2);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("blob.bin")).expect("overwritten binary"),
        "plain text now\n"
    );

    assert!(!results[2].2);
    assert!(results[2].3.contains("exceeds maximum edit limit"));

    assert_eq!(results[3].1, ToolKind::Unknown);
    assert!(!results[3].2);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn edit_rejects_stale_file_modified_during_approval_window() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let target = ws.path().join("race.txt");
    std::fs::write(&target, "before\n").expect("write");

    let provider = StepSequenceProvider::new(vec![
        vec![call(
            "e-race",
            "edit",
            r#"{"path":"race.txt","old_text":"before","new_text":"after"}"#,
        )],
        vec![ProviderEvent::TextDelta("done".to_string())],
    ]);

    let mut handle =
        AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, false), provider)
            .await
            .expect("start");
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "edit race".to_string(),
        })
        .await
        .expect("send");

    let mut outcome = None;
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                std::fs::write(&target, "external change\n").expect("external write");
                handle
                    .send(Command::ResolveApproval {
                        tool_call_id: request.tool_call_id,
                        decision: ApprovalDecision::AllowOnce,
                        feedback: None,
                    })
                    .await
                    .expect("approve");
            }
            Event::ToolCallCompleted { ok, output, .. } => outcome = Some((ok, output)),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }

    let (ok, output) = outcome.expect("tool outcome");
    assert!(!ok);
    assert!(output.contains("changed on disk while awaiting approval"));
    assert_eq!(
        std::fs::read_to_string(&target).expect("external change preserved"),
        "external change\n"
    );

    handle.shutdown().await.expect("shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn workspace_rejects_fifo_and_approval_window_symlink_swap() {
    use std::os::unix::fs::symlink;

    let outer = TempDir::new().expect("outer");
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let outside_target = outer.path().join("outside.txt");
    std::fs::write(&outside_target, "untouched\n").expect("write outside");

    let fifo_path = ws.path().join("named.pipe");
    let mkfifo_ok = std::process::Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(mkfifo_ok, "mkfifo should succeed on unix test hosts");

    let provider = StepSequenceProvider::new(vec![
        vec![
            call("r-fifo", "read", r#"{"path":"named.pipe"}"#),
            call(
                "w-swap",
                "write",
                r#"{"path":"swap.txt","content":"compromised"}"#,
            ),
        ],
        vec![ProviderEvent::TextDelta("safe".to_string())],
    ]);

    let mut handle =
        AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, false), provider)
            .await
            .expect("start");
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "fifo and swap".to_string(),
        })
        .await
        .expect("send");

    let mut results = Vec::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                symlink(&outside_target, ws.path().join("swap.txt")).expect("swap symlink");
                handle
                    .send(Command::ResolveApproval {
                        tool_call_id: request.tool_call_id,
                        decision: ApprovalDecision::AllowOnce,
                        feedback: None,
                    })
                    .await
                    .expect("approve");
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

    assert_eq!(results.len(), 2);
    assert!(!results[0].1 && results[0].2.contains("not a regular file"));
    assert!(!results[1].1 && results[1].2.contains("escapes workspace boundary"));
    assert_eq!(
        std::fs::read_to_string(&outside_target).expect("outside intact"),
        "untouched\n"
    );

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn deny_with_feedback_records_guidance_and_delivers_it_in_same_turn() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let provider = StepSequenceProvider::new(vec![
        vec![call(
            "w-wrong",
            "write",
            r#"{"path":"wrong.txt","content":"bad"}"#,
        )],
        vec![call(
            "w-right",
            "write",
            r#"{"path":"right.txt","content":"good"}"#,
        )],
        vec![ProviderEvent::TextDelta("corrected".to_string())],
    ]);

    let mut handle = AgentRuntime::start_session_with_provider(
        cfg(&ws, &sessions, false),
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "create right file".to_string(),
        })
        .await
        .expect("send prompt");

    let mut tool_outputs = Vec::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                if request.tool_call_id.as_str() == "w-wrong" {
                    handle
                        .send(Command::ResolveApproval {
                            tool_call_id: request.tool_call_id,
                            decision: ApprovalDecision::Deny,
                            feedback: Some("write\tright.txt\x07 instead\nplease".to_string()),
                        })
                        .await
                        .expect("deny with feedback");
                } else {
                    handle
                        .send(Command::ResolveApproval {
                            tool_call_id: request.tool_call_id,
                            decision: ApprovalDecision::AllowOnce,
                            feedback: None,
                        })
                        .await
                        .expect("allow corrected");
                }
            }
            Event::ToolCallCompleted { ok, output, .. } => tool_outputs.push((ok, output)),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");

    assert_eq!(tool_outputs.len(), 2);
    assert!(!tool_outputs[0].0);
    assert_eq!(
        tool_outputs[0].1,
        "user denied write wrong.txt: write right.txt instead please"
    );
    assert!(tool_outputs[1].0);
    assert!(!ws.path().join("wrong.txt").exists());
    assert_eq!(
        std::fs::read_to_string(ws.path().join("right.txt")).expect("right.txt"),
        "good"
    );

    let requests = provider.seen_requests.lock().expect("lock requests");
    assert_eq!(requests.len(), 3);
    assert!(requests[1].messages.iter().any(|m| matches!(
        m,
        crate::llm::Message::Tool { ok: false, content, .. }
            if content == "user denied write wrong.txt: write right.txt instead please"
    )));
    let journal_raw =
        std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    assert!(journal_raw.contains("user denied write wrong.txt: write right.txt instead please"));
}

#[cfg(unix)]
#[tokio::test]
async fn edit_via_symlink_parent_updates_canonical_target_not_lexical_sibling() {
    use std::os::unix::fs::symlink;

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::create_dir_all(ws.path().join("dir_a")).expect("mkdir dir_a");
    std::fs::create_dir_all(ws.path().join("dir_x/dir_y")).expect("mkdir dir_x/dir_y");
    std::fs::write(ws.path().join("dir_x/target.txt"), "hello\n").expect("write real");
    std::fs::write(ws.path().join("dir_a/target.txt"), "untouched\n").expect("write sibling");
    symlink(
        ws.path().join("dir_x/dir_y"),
        ws.path().join("dir_a/link_b"),
    )
    .expect("symlink");

    let provider = StepSequenceProvider::new(vec![
        vec![call(
            "e-sym-parent",
            "edit",
            r#"{"path":"dir_a/link_b/../target.txt","old_text":"hello","new_text":"updated"}"#,
        )],
        vec![ProviderEvent::TextDelta("done".to_string())],
    ]);

    let mut handle =
        AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, false), provider)
            .await
            .expect("start");
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "edit via symlink".to_string(),
        })
        .await
        .expect("send");

    let mut outcome = None;
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                assert_eq!(request.summary, "edit dir_x/target.txt");
                let diff = request.diff_preview.expect("diff preview");
                assert!(diff.contains("--- a/dir_x/target.txt"));
                assert!(diff.contains("+++ b/dir_x/target.txt"));
                handle
                    .send(Command::ResolveApproval {
                        tool_call_id: request.tool_call_id,
                        decision: ApprovalDecision::AllowOnce,
                        feedback: None,
                    })
                    .await
                    .expect("approve");
            }
            Event::ToolCallCompleted { ok, output, .. } => outcome = Some((ok, output)),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");

    let (ok, output) = outcome.expect("tool outcome");
    assert!(ok, "edit failed: {output}");
    assert!(output.contains("edited dir_x/target.txt"));
    assert_eq!(
        std::fs::read_to_string(ws.path().join("dir_x/target.txt")).expect("real target"),
        "updated\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("dir_a/target.txt")).expect("lexical sibling"),
        "untouched\n"
    );
}

#[tokio::test]
async fn write_rejects_stale_modification_creation_and_in_workspace_symlink_swap() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let existing = ws.path().join("existing.txt");
    let other = ws.path().join("other.txt");
    std::fs::write(&existing, "v1\n").expect("write existing");
    std::fs::write(&other, "precious\n").expect("write other");

    let provider = StepSequenceProvider::new(vec![
        vec![
            call(
                "w-mod",
                "write",
                r#"{"path":"existing.txt","content":"overwrite\n"}"#,
            ),
            call(
                "w-new",
                "write",
                r#"{"path":"created.txt","content":"overwrite\n"}"#,
            ),
            call(
                "w-swap",
                "write",
                r#"{"path":"swapped.txt","content":"overwrite\n"}"#,
            ),
        ],
        vec![ProviderEvent::TextDelta("done".to_string())],
    ]);

    let mut handle =
        AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, false), provider)
            .await
            .expect("start");
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "write races".to_string(),
        })
        .await
        .expect("send");

    let mut results = Vec::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                match request.tool_call_id.as_str() {
                    "w-mod" => std::fs::write(&existing, "v2-concurrent\n").expect("modify"),
                    "w-new" => {
                        std::fs::write(ws.path().join("created.txt"), "created-concurrent\n")
                            .expect("create");
                    }
                    "w-swap" => {
                        #[cfg(unix)]
                        std::os::unix::fs::symlink(&other, ws.path().join("swapped.txt"))
                            .expect("in-workspace symlink");
                        #[cfg(not(unix))]
                        std::fs::write(ws.path().join("swapped.txt"), "concurrent\n")
                            .expect("create");
                    }
                    other_id => panic!("unexpected approval {other_id}"),
                }
                handle
                    .send(Command::ResolveApproval {
                        tool_call_id: request.tool_call_id,
                        decision: ApprovalDecision::AllowOnce,
                        feedback: None,
                    })
                    .await
                    .expect("approve");
            }
            Event::ToolCallCompleted { ok, output, .. } => results.push((ok, output)),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");

    assert_eq!(results.len(), 3);
    for (ok, output) in &results {
        assert!(!ok, "stale write unexpectedly succeeded: {output}");
        assert!(output.contains("while awaiting approval"), "got: {output}");
    }
    assert_eq!(
        std::fs::read_to_string(&existing).expect("existing"),
        "v2-concurrent\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("created.txt")).expect("created"),
        "created-concurrent\n"
    );
    assert_eq!(
        std::fs::read_to_string(&other).expect("other"),
        "precious\n"
    );
}
