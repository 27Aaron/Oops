use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event, ToolCallId};
use tempfile::TempDir;
use tokio::sync::{Barrier, Notify, mpsc};
use tokio_util::sync::CancellationToken;

use crate::llm::{
    CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
};
use crate::{AgentRuntime, SessionConfig, journal_path};

#[tokio::test]
async fn concurrent_explore_subagents_use_fast_model_isolate_context_and_link_journals() {
    struct ConcurrentExploreProvider {
        barrier: Arc<Barrier>,
        parent_requests: Mutex<Vec<CompletionRequest>>,
        child_models: Mutex<Vec<String>>,
    }

    impl Provider for ConcurrentExploreProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let is_child = request.messages.first().is_some_and(|m| {
                matches!(m, Message::User { content } if content.contains("[Subagent role: explore"))
            });

            if !is_child {
                let step = {
                    let mut guard = self.parent_requests.lock().expect("lock");
                    guard.push(request);
                    guard.len()
                };
                return Box::pin(async move {
                    if step == 1 {
                        let _ = tx
                            .send(ProviderEvent::ToolCall(ToolCallRequest {
                                id: ToolCallId::parse("call-sub-a").expect("id"),
                                name: "subagent".to_string(),
                                arguments_json: r#"{"role":"explore","prompt":"inspect mod_a.rs"}"#
                                    .to_string(),
                            }))
                            .await;
                        let _ = tx
                            .send(ProviderEvent::ToolCall(ToolCallRequest {
                                id: ToolCallId::parse("call-sub-b").expect("id"),
                                name: "subagent".to_string(),
                                arguments_json: r#"{"role":"explore","prompt":"inspect mod_b.rs"}"#
                                    .to_string(),
                            }))
                            .await;
                    } else {
                        let _ = tx
                            .send(ProviderEvent::TextDelta("combined findings".to_string()))
                            .await;
                    }
                    Ok(())
                });
            }

            // Child subagent path
            let has_tool_result = request
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool { .. }));
            let is_a = request.messages.first().is_some_and(
                |m| matches!(m, Message::User { content } if content.contains("mod_a.rs")),
            );
            self.child_models
                .lock()
                .expect("lock")
                .push(request.model.clone());
            let barrier = Arc::clone(&self.barrier);

            Box::pin(async move {
                if !has_tool_result {
                    // Barrier proves both subagents truly run concurrently in the same turn!
                    barrier.wait().await;
                    let path = if is_a { "mod_a.rs" } else { "mod_b.rs" };
                    let call_id = if is_a { "child-read-a" } else { "child-read-b" };
                    let _ = tx
                        .send(ProviderEvent::ToolCall(ToolCallRequest {
                            id: ToolCallId::parse(call_id).expect("id"),
                            name: "read".to_string(),
                            arguments_json: format!(r#"{{"path":"{path}"}}"#),
                        }))
                        .await;
                } else {
                    let summary = if is_a {
                        "CONCISE_SUMMARY_A"
                    } else {
                        "CONCISE_SUMMARY_B"
                    };
                    let _ = tx.send(ProviderEvent::TextDelta(summary.to_string())).await;
                }
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(
        ws.path().join("mod_a.rs"),
        "VERBOSE_RAW_FILE_BODY_ALPHA_12345\n",
    )
    .expect("a");
    std::fs::write(
        ws.path().join("mod_b.rs"),
        "VERBOSE_RAW_FILE_BODY_BETA_67890\n",
    )
    .expect("b");

    let provider = Arc::new(ConcurrentExploreProvider {
        barrier: Arc::new(Barrier::new(2)),
        parent_requests: Mutex::new(Vec::new()),
        child_models: Mutex::new(Vec::new()),
    });

    let cfg = Config {
        model: "main-heavy-model".to_string(),
        fast_model: Some("fast-explore-model".to_string()),
        ..Config::default()
    };

    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: cfg,
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(sessions.path().join("missing.md")),
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start parent");
    let parent_id = session.session_id().clone();
    let _ = session.next_event().await;

    session
        .send(Command::SubmitPrompt {
            prompt: "explore both modules concurrently".to_string(),
        })
        .await
        .expect("send");

    let mut child_ids = Vec::new();
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::SubagentStatus {
                child_session_id,
                done: true,
                ..
            } => child_ids.push(child_session_id),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("parent turn failed: {reason}"),
            _ => {}
        }
    }
    session.shutdown().await.expect("shutdown");

    // 1. Both explore subagents used `fast_model`!
    let models = provider.child_models.lock().expect("lock");
    assert!(!models.is_empty());
    assert!(models.iter().all(|m| m == "fast-explore-model"));

    // 2. Parent context received ONLY concise summaries — never the verbose raw file bodies!
    let parent_reqs = provider.parent_requests.lock().expect("lock");
    assert_eq!(parent_reqs.len(), 2);
    let tool_texts: Vec<&str> = parent_reqs[1]
        .messages
        .iter()
        .filter_map(|m| match m {
            Message::Tool { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_texts.len(), 2);
    assert!(tool_texts[0].contains("CONCISE_SUMMARY_A"));
    assert!(tool_texts[1].contains("CONCISE_SUMMARY_B"));
    assert!(!tool_texts[0].contains("VERBOSE_RAW_FILE_BODY_ALPHA"));
    assert!(!tool_texts[1].contains("VERBOSE_RAW_FILE_BODY_BETA"));

    // 3. Each child subagent wrote an independent journal linked to parent_session_id!
    assert_eq!(child_ids.len(), 2);
    for child_id in child_ids {
        let raw = std::fs::read_to_string(journal_path(sessions.path(), &child_id))
            .expect("child journal exists");
        assert!(
            raw.contains(&format!("\"parent_session_id\":\"{parent_id}\"")),
            "child journal missing parent link: {raw}"
        );
    }
}

#[tokio::test]
async fn cancelling_parent_turn_immediately_aborts_running_subagent() {
    struct BlockingSubagentProvider {
        child_started: Arc<Notify>,
        child_cancelled: Arc<Notify>,
    }

    impl Provider for BlockingSubagentProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let is_child = request.messages.first().is_some_and(
                |m| matches!(m, Message::User { content } if content.contains("[Subagent role:")),
            );
            let started = Arc::clone(&self.child_started);
            let cancelled = Arc::clone(&self.child_cancelled);
            Box::pin(async move {
                if !is_child {
                    let _ = tx
                        .send(ProviderEvent::ToolCall(ToolCallRequest {
                            id: ToolCallId::parse("call-sub-block").expect("id"),
                            name: "subagent".to_string(),
                            arguments_json: r#"{"role":"explore","prompt":"block forever"}"#
                                .to_string(),
                        }))
                        .await;
                    return Ok(());
                }
                started.notify_one();
                cancel.cancelled().await;
                cancelled.notify_one();
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let child_started = Arc::new(Notify::new());
    let child_cancelled = Arc::new(Notify::new());

    let provider = Arc::new(BlockingSubagentProvider {
        child_started: Arc::clone(&child_started),
        child_cancelled: Arc::clone(&child_cancelled),
    });

    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: Config::default(),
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
            prompt: "delegate blocking task".to_string(),
        })
        .await
        .expect("send");

    child_started.notified().await;
    session.send(Command::CancelTurn).await.expect("cancel");

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        child_cancelled.notified(),
    )
    .await
    .expect("child subagent must cancel promptly");

    while let Some(ev) = session.next_event().await {
        if matches!(ev, Event::TurnFailed { .. }) {
            break;
        }
    }
    session.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn worktree_subagent_isolates_edits_cleans_up_when_clean_and_reports_diff_when_dirty() {
    struct WorktreeTestProvider {
        parent_calls: Mutex<usize>,
    }

    impl Provider for WorktreeTestProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let first_user = request.messages.first().and_then(|m| match m {
                Message::User { content } => Some(content.as_str()),
                _ => None,
            });
            let is_child = first_user.is_some_and(|c| c.contains("[Subagent role: general]"));
            let has_tool = request
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool { .. }));

            if !is_child {
                let step = {
                    let mut guard = self.parent_calls.lock().expect("lock");
                    *guard += 1;
                    *guard
                };
                return Box::pin(async move {
                    match step {
                        1 => {
                            let _ = tx
                                .send(ProviderEvent::ToolCall(ToolCallRequest {
                                    id: ToolCallId::parse("call-wt-clean").expect("id"),
                                    name: "subagent".to_string(),
                                    arguments_json: r#"{"role":"general","prompt":"just inspect without editing","worktree":true}"#.to_string(),
                                }))
                                .await;
                        }
                        2 => {
                            let _ = tx
                                .send(ProviderEvent::TextDelta("clean done".to_string()))
                                .await;
                        }
                        3 => {
                            let _ = tx
                                .send(ProviderEvent::ToolCall(ToolCallRequest {
                                    id: ToolCallId::parse("call-wt-dirty").expect("id"),
                                    name: "subagent".to_string(),
                                    arguments_json: r#"{"role":"general","prompt":"edit app.txt in worktree","worktree":true}"#.to_string(),
                                }))
                                .await;
                        }
                        _ => {
                            let _ = tx
                                .send(ProviderEvent::TextDelta("dirty done".to_string()))
                                .await;
                        }
                    }
                    Ok(())
                });
            }

            let should_edit = first_user.is_some_and(|c| c.contains("edit app.txt"));
            Box::pin(async move {
                if should_edit && !has_tool {
                    let _ = tx
                        .send(ProviderEvent::ToolCall(ToolCallRequest {
                            id: ToolCallId::parse("child-edit").expect("id"),
                            name: "write".to_string(),
                            arguments_json: r#"{"path":"app.txt","content":"WORKTREE_UPDATED\n"}"#
                                .to_string(),
                        }))
                        .await;
                } else {
                    let _ = tx
                        .send(ProviderEvent::TextDelta("child finished".to_string()))
                        .await;
                }
                Ok(())
            })
        }
    }

    // 1. Non-git workspace fails gracefully without erroring the whole session.
    let non_git = TempDir::new().expect("non-git");
    assert!(
        crate::worktree::PreparedWorktree::create(non_git.path(), None)
            .await
            .is_err()
    );

    // 2. Real git repo tests both clean auto-cleanup and dirty preserved diff report.
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(ws.path().join("app.txt"), "MAIN_ORIGINAL\n").expect("seed app.txt");

    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(ws.path())
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {:?} failed", args);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    run_git(&["init", "-q"]);
    run_git(&["add", "app.txt"]);
    run_git(&["commit", "-q", "-m", "init"]);

    let provider = Arc::new(WorktreeTestProvider {
        parent_calls: Mutex::new(0),
    });
    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: Config::default(),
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

    // Turn 1: clean worktree -> auto-cleaned up!
    session
        .send(Command::SubmitPrompt {
            prompt: "run clean wt".to_string(),
        })
        .await
        .expect("turn 1");
    let mut clean_output = String::new();
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::ToolCallCompleted { output, .. } => clean_output = output,
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("turn 1 failed: {reason}"),
            _ => {}
        }
    }
    assert!(
        clean_output.contains("[worktree cleaned up: no changes]"),
        "got: {clean_output}"
    );
    assert_eq!(
        run_git(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );

    // Turn 2: dirty worktree -> main workspace untouched, branch & diff reported!
    session
        .send(Command::SubmitPrompt {
            prompt: "run dirty wt".to_string(),
        })
        .await
        .expect("turn 2");
    let mut dirty_output = String::new();
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::ToolCallCompleted { output, .. } => dirty_output = output,
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("turn 2 failed: {reason}"),
            _ => {}
        }
    }
    session.shutdown().await.expect("shutdown");

    assert!(
        dirty_output.contains("[worktree preserved]"),
        "got: {dirty_output}"
    );
    assert!(
        dirty_output.contains("branch: oops-wt-"),
        "got: {dirty_output}"
    );
    assert!(
        dirty_output.contains("WORKTREE_UPDATED"),
        "got: {dirty_output}"
    );
    // Main workspace file is 100% untouched!
    assert_eq!(
        std::fs::read_to_string(ws.path().join("app.txt")).expect("read main app.txt"),
        "MAIN_ORIGINAL\n"
    );
}
