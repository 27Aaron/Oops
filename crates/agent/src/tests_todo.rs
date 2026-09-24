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
