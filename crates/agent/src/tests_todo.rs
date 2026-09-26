use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event, TodoItem, TodoStatus, ToolCallId};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Provider, ProviderEvent, ProviderFuture, ToolCallRequest};
use crate::{AgentRuntime, SessionConfig, journal_path};

struct TodoScriptedProvider {
    steps: Mutex<Vec<Vec<ProviderEvent>>>,
}

impl TodoScriptedProvider {
    fn new(steps: Vec<Vec<ProviderEvent>>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps),
        })
    }
}

impl Provider for TodoScriptedProvider {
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
async fn todo_write_persists_to_journal_before_emitting_and_restores_on_resume() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let provider = TodoScriptedProvider::new(vec![
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call-todo-1").expect("id"),
            name: "todo_write".to_string(),
            arguments_json: r#"{"items":[
                {"id":"1","content":"Audit module","status":"completed"},
                {"id":"2","content":"Implement feature","status":"in_progress"},
                {"id":"3","content":"Wait on external API","status":"blocked"}
            ]}"#
            .to_string(),
        })],
        vec![ProviderEvent::TextDelta("tracked".to_string())],
    ]);

    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(sessions.path().join("missing.md")),
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");
    let session_id = session.session_id().clone();
    let _ = session.next_event().await;

    session
        .send(Command::SubmitPrompt {
            prompt: "track tasks".to_string(),
        })
        .await
        .expect("send");

    let expected = vec![
        TodoItem {
            id: "1".to_string(),
            content: "Audit module".to_string(),
            status: TodoStatus::Completed,
        },
        TodoItem {
            id: "2".to_string(),
            content: "Implement feature".to_string(),
            status: TodoStatus::InProgress,
        },
        TodoItem {
            id: "3".to_string(),
            content: "Wait on external API".to_string(),
            status: TodoStatus::Blocked,
        },
    ];

    let mut saw_todo_event = false;
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::TodoListUpdated { items } => {
                assert_eq!(items, expected);
                // Durability invariant: journal must already contain TodoListUpdated on disk!
                let raw = std::fs::read_to_string(journal_path(sessions.path(), &session_id))
                    .expect("journal readable");
                assert!(raw.contains("\"type\":\"todo_list_updated\""));
                saw_todo_event = true;
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("turn failed: {reason}"),
            _ => {}
        }
    }
    assert!(saw_todo_event);
    session.shutdown().await.expect("shutdown");

    // Resume session and verify unfinished task list is emitted automatically on startup.
    let mut resumed = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id),
            global_instructions_path: Some(sessions.path().join("missing.md")),
        },
        TodoScriptedProvider::new(vec![]),
    )
    .await
    .expect("resume session");

    let mut restored_todos = None;
    for _ in 0..3 {
        if let Some(Event::TodoListUpdated { items }) = resumed.next_event().await {
            restored_todos = Some(items);
            break;
        }
    }
    resumed.shutdown().await.expect("shutdown resumed");
    assert_eq!(restored_todos, Some(expected));
}

#[tokio::test]
async fn todo_write_bg_task_ops_and_subagent_ask_rules_obey_permission_gate() {
    use oops_proto::{ApprovalDecision, PermissionMode, PermissionRules};

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let cfg = Config {
        permission_mode: PermissionMode::Plan,
        permissions: PermissionRules {
            allow: Vec::new(),
            ask: vec!["subagent".to_string()],
            deny: vec!["todo_write".to_string(), "bash".to_string()],
        },
        ..Config::default()
    };

    let prov = TodoScriptedProvider::new(vec![
        vec![
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("c-todo").expect("id"),
                name: "todo_write".to_string(),
                arguments_json: r#"{"items":[{"id":"1","content":"t","status":"pending"}]}"#
                    .to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("c-bg").expect("id"),
                name: "bash".to_string(),
                arguments_json: r#"{"task_action":"list"}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("c-sub").expect("id"),
                name: "subagent".to_string(),
                arguments_json: r#"{"role":"explore","prompt":"quick check"}"#.to_string(),
            }),
        ],
        // Child subagent reply + parent final reply
        vec![ProviderEvent::TextDelta("child-ok".to_string())],
        vec![ProviderEvent::TextDelta("parent-ok".to_string())],
    ]);

    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: cfg,
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(sessions.path().join("missing.md")),
        },
        prov,
    )
    .await
    .expect("start");
    let _ = session.next_event().await;

    session
        .send(Command::SubmitPrompt {
            prompt: "test admission".to_string(),
        })
        .await
        .expect("send");

    let mut todo_ok = None;
    let mut bg_ok = None;
    let mut sub_approval_seen = false;
    let mut sub_ok = None;
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                assert_eq!(request.tool_call_id.as_str(), "c-sub");
                sub_approval_seen = true;
                session
                    .send(Command::ResolveApproval {
                        tool_call_id: request.tool_call_id,
                        decision: ApprovalDecision::AllowOnce,
                        feedback: None,
                    })
                    .await
                    .expect("approve subagent");
            }
            Event::ToolCallCompleted {
                tool_call_id, ok, ..
            } => match tool_call_id.as_str() {
                "c-todo" => todo_ok = Some(ok),
                "c-bg" => bg_ok = Some(ok),
                "c-sub" => sub_ok = Some(ok),
                _ => {}
            },
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    session.shutdown().await.expect("shutdown");

    assert_eq!(todo_ok, Some(false), "deny rule must block todo_write");
    assert_eq!(bg_ok, Some(false), "deny/plan must block bash task_action");
    assert!(
        sub_approval_seen,
        "ask=subagent must emit ApprovalRequested"
    );
    assert_eq!(sub_ok, Some(true), "approved subagent must succeed");
}
