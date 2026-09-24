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
