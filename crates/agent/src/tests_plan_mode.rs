use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event, PermissionMode, ToolCallId};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{
    CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
};
use crate::{AgentRuntime, SessionConfig};

struct PlanRecordingProvider {
    steps: Mutex<Vec<Vec<ProviderEvent>>>,
    requests: Mutex<Vec<CompletionRequest>>,
}

impl PlanRecordingProvider {
    fn new(steps: Vec<Vec<ProviderEvent>>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps),
            requests: Mutex::new(Vec::new()),
        })
    }
}

impl Provider for PlanRecordingProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        self.requests.lock().expect("lock requests").push(request);
        let next = {
            let mut guard = self.steps.lock().expect("lock steps");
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

#[tokio::test]
async fn plan_mode_blocks_mutations_preserves_cache_prefix_and_executes_after_approval() {
    let ws = TempDir::new().expect("workspace");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(ws.path().join("lib.rs"), "pub fn v() -> u32 { 1 }\n").expect("seed file");

    let provider = PlanRecordingProvider::new(vec![
        // Turn 1 (default baseline)
        vec![ProviderEvent::TextDelta("baseline".to_string())],
        // Turn 2 step 1 (plan mode): tries read (allowed) + write & bash (both blocked at runtime)
        vec![
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-read").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"lib.rs"}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-write").expect("id"),
                name: "write".to_string(),
                arguments_json: r#"{"path":"lib.rs","content":"mutated"}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-bash").expect("id"),
                name: "bash".to_string(),
                arguments_json: r#"{"command":"touch nope"}"#.to_string(),
            }),
        ],
        // Turn 2 step 2 (plan mode): outputs structured plan
        vec![ProviderEvent::TextDelta(
            "## Plan\n1. Update lib.rs to return 2.\n".to_string(),
        )],
        // Turn 3 step 1 (after approving plan into accept-edits): writes lib.rs cleanly
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call-exec-write").expect("id"),
            name: "write".to_string(),
            arguments_json: r#"{"path":"lib.rs","content":"pub fn v() -> u32 { 2 }\n"}"#
                .to_string(),
        })],
        // Turn 3 step 2
        vec![ProviderEvent::TextDelta("implemented plan".to_string())],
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
            global_instructions_path: Some(sessions.path().join("missing-global.md")),
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");
    let _ = session.next_event().await;

    // Turn 1: default mode baseline
    session
        .send(Command::SubmitPrompt {
            prompt: "hello".to_string(),
        })
        .await
        .expect("turn 1");
    while let Some(ev) = session.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    // Switch to Plan Mode
    session
        .send(Command::SwitchPermissionMode {
            mode: PermissionMode::Plan,
        })
        .await
        .expect("switch to plan");
    assert!(matches!(
        session.next_event().await,
        Some(Event::PermissionModeUpdated {
            mode: PermissionMode::Plan
        })
    ));

    // Turn 2: plan research & attempted mutations
    session
        .send(Command::SubmitPrompt {
            prompt: "plan updating lib.rs".to_string(),
        })
        .await
        .expect("turn 2");

    let mut read_ok = false;
    let mut write_denied = false;
    let mut bash_denied = false;
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::ApprovalRequested { .. } => {
                panic!("plan mode must deny mutations without approval prompts");
            }
            Event::ToolCallCompleted {
                tool_call_id,
                ok,
                output,
                ..
            } => match tool_call_id.as_str() {
                "call-read" => {
                    assert!(ok, "read must succeed in plan mode: {output}");
                    read_ok = true;
                }
                "call-write" => {
                    assert!(!ok);
                    assert!(output.contains("plan (read-only) mode"), "got: {output}");
                    write_denied = true;
                }
                "call-bash" => {
                    assert!(!ok);
                    assert!(output.contains("plan (read-only) mode"), "got: {output}");
                    bash_denied = true;
                }
                _ => {}
            },
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("plan turn failed: {reason}"),
            _ => {}
        }
    }
    assert!(read_ok && write_denied && bash_denied);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("lib.rs")).expect("read lib.rs"),
        "pub fn v() -> u32 { 1 }\n"
    );

    // User approves plan -> switch to accept-edits and execute
    session
        .send(Command::SwitchPermissionMode {
            mode: PermissionMode::AcceptEdits,
        })
        .await
        .expect("switch to accept-edits");
    assert!(matches!(
        session.next_event().await,
        Some(Event::PermissionModeUpdated {
            mode: PermissionMode::AcceptEdits
        })
    ));

    session
        .send(Command::SubmitPrompt {
            prompt: "Plan approved. Implement it.".to_string(),
        })
        .await
        .expect("turn 3");
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("exec turn failed: {reason}"),
            _ => {}
        }
    }
    session.shutdown().await.expect("shutdown");

    assert_eq!(
        std::fs::read_to_string(ws.path().join("lib.rs")).expect("read updated lib.rs"),
        "pub fn v() -> u32 { 2 }\n"
    );

    // Verify 100% Prompt Cache stability across default -> plan -> accept-edits!
    let reqs = provider.requests.lock().expect("lock requests");
    assert_eq!(reqs.len(), 5);
    let serialize_tools = |tools: &[crate::tools::ToolDefinition]| {
        serde_json::to_vec(
            &tools
                .iter()
                .map(|t| (t.name, t.description, t.parameters_schema))
                .collect::<Vec<_>>(),
        )
        .expect("serialize tools")
    };
    let base_prompt = &reqs[0].system_prompt;
    let base_tools = serialize_tools(reqs[0].tools);
    for req in reqs.iter() {
        assert_eq!(&req.system_prompt, base_prompt);
        assert_eq!(serialize_tools(req.tools), base_tools);
    }

    // Plan mode directive appeared only in the dynamic user message during plan mode,
    // and disappeared after switching to accept-edits while preserving the confirmed plan.
    let plan_turn_user = reqs[1]
        .messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::User { content } => Some(content.as_str()),
            _ => None,
        })
        .expect("plan user message");
    assert!(plan_turn_user.contains("<runtime_mode mode=\"plan\">"));

    let exec_req_messages = &reqs[3].messages;
    assert!(exec_req_messages.iter().any(|m| matches!(
        m,
        Message::Assistant { content, .. } if content.contains("Update lib.rs to return 2")
    )));
    assert!(
        !exec_req_messages
            .iter()
            .any(|m| matches!(m, Message::User { content } if content.contains("<runtime_mode")))
    );
}
