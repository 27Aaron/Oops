use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event, MAX_INSTRUCTIONS_BYTES, ToolCallId};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Provider, ProviderEvent, ProviderFuture, ToolCallRequest};
use crate::{AgentError, AgentRuntime, SessionConfig};

struct RecordingProvider {
    steps: Mutex<Vec<Vec<ProviderEvent>>>,
    seen_prompts: Mutex<Vec<String>>,
}

impl RecordingProvider {
    fn new(steps: Vec<Vec<ProviderEvent>>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps),
            seen_prompts: Mutex::new(Vec::new()),
        })
    }

    fn prompts(&self) -> Vec<String> {
        self.seen_prompts.lock().expect("lock prompts").clone()
    }
}

impl Provider for RecordingProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        self.seen_prompts
            .lock()
            .expect("lock prompts")
            .push(request.system_prompt);
        let next_step = {
            let mut guard = self.steps.lock().expect("lock steps");
            if guard.is_empty() {
                vec![ProviderEvent::TextDelta("ok".to_string())]
            } else {
                guard.remove(0)
            }
        };
        Box::pin(async move {
            for ev in next_step {
                if tx.send(ev).await.is_err() {
                    return Ok(());
                }
            }
            Ok(())
        })
    }
}

async fn run_prompt_to_completion(session: &mut crate::SessionHandle, prompt: &str) {
    session
        .send(Command::SubmitPrompt {
            prompt: prompt.to_string(),
        })
        .await
        .expect("send prompt");
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::TurnCompleted { .. } => return,
            Event::TurnFailed { reason, .. } => panic!("turn failed unexpectedly: {reason}"),
            _ => {}
        }
    }
    panic!("session closed before turn completion");
}

#[tokio::test]
async fn composes_three_tier_instructions_in_order_and_keeps_prefix_immutable() {
    let ws = TempDir::new().expect("workspace");
    let xdg = TempDir::new().expect("xdg");
    let sessions = TempDir::new().expect("sessions");

    let global_file = xdg.path().join("AGENTS.md");
    std::fs::write(&global_file, "Global rule: prefer concise answers.\n").expect("write global");
    std::fs::write(
        ws.path().join("AGENTS.md"),
        "Workspace rule: run cargo test.\n",
    )
    .expect("write ws agents");
    std::fs::create_dir_all(ws.path().join(".oops")).expect("mkdir .oops");
    std::fs::write(
        ws.path().join(".oops").join("AGENTS.md"),
        "Local rule: focus on crates/agent.\n",
    )
    .expect("write local agents");
    std::fs::write(ws.path().join("sample.txt"), "hello\n").expect("write sample");

    let provider = RecordingProvider::new(vec![
        // Turn 1, Step 1: call `read`
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call-1").expect("id"),
            name: "read".to_string(),
            arguments_json: r#"{"path":"sample.txt"}"#.to_string(),
        })],
        // Turn 1, Step 2: finish turn
        vec![ProviderEvent::TextDelta("done 1".to_string())],
        // Turn 2 (after modifying AGENTS.md on disk mid-session!): must still send immutable prefix
        vec![ProviderEvent::TextDelta("done 2".to_string())],
    ]);

    let config = Config {
        system_prompt: "Base oops instructions.".to_string(),
        ..Config::default()
    };

    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            yolo: false,
            config: config.clone(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(global_file.clone()),
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");

    let session_id = session.session_id().clone();
    assert!(matches!(
        session.next_event().await,
        Some(Event::SessionStarted { .. })
    ));

    run_prompt_to_completion(&mut session, "read sample").await;

    // Modify workspace AGENTS.md while session is live: active session prefix MUST stay immutable.
    std::fs::write(ws.path().join("AGENTS.md"), "MUTATED MID-SESSION").expect("mutate agents");
    run_prompt_to_completion(&mut session, "follow up").await;
    session.shutdown().await.expect("shutdown");

    let seen = provider.prompts();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0], seen[1]);
    assert_eq!(seen[1], seen[2]);
    assert!(!seen[2].contains("MUTATED MID-SESSION"));

    let base_idx = seen[0].find("Base oops instructions.").expect("base");
    let global_idx = seen[0]
        .find("Global rule: prefer concise answers.")
        .expect("global");
    let ws_idx = seen[0]
        .find("Workspace rule: run cargo test.")
        .expect("workspace");
    let local_idx = seen[0]
        .find("Local rule: focus on crates/agent.")
        .expect("local");
    assert!(base_idx < global_idx && global_idx < ws_idx && ws_idx < local_idx);

    // Resuming the session composes instructions cleanly at resume startup.
    std::fs::write(
        ws.path().join("AGENTS.md"),
        "Workspace rule: run cargo test.\n",
    )
    .expect("restore agents");
    let resumed_provider =
        RecordingProvider::new(vec![vec![ProviderEvent::TextDelta("resumed".to_string())]]);
    let mut resumed = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            yolo: false,
            config,
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id),
            global_instructions_path: Some(global_file),
        },
        Arc::clone(&resumed_provider) as Arc<dyn Provider>,
    )
    .await
    .expect("resume session");
    let _ = resumed.next_event().await; // SessionStarted
    let _ = resumed.next_event().await; // SessionHistory
    run_prompt_to_completion(&mut resumed, "after resume").await;
    resumed.shutdown().await.expect("shutdown resumed");

    assert_eq!(resumed_provider.prompts()[0], seen[0]);
}

#[tokio::test]
async fn skips_missing_instructions_and_truncates_oversized_utf8_cleanly() {
    let ws = TempDir::new().expect("workspace");
    let sessions = TempDir::new().expect("sessions");
    let missing_global = ws.path().join("nonexistent-global.md");

    // 1. All optional files missing -> exact base prompt
    let provider_empty = RecordingProvider::new(vec![vec![ProviderEvent::TextDelta("ok".into())]]);
    let mut s1 = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            yolo: false,
            config: Config::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(missing_global),
        },
        Arc::clone(&provider_empty) as Arc<dyn Provider>,
    )
    .await
    .expect("start without AGENTS.md");
    let _ = s1.next_event().await;
    run_prompt_to_completion(&mut s1, "hi").await;
    s1.shutdown().await.expect("shutdown");
    assert_eq!(provider_empty.prompts()[0], Config::default().system_prompt);

    // 2. Oversized file with a 3-byte UTF-8 character straddling the 32 KiB cap
    let mut oversized = "a".repeat(MAX_INSTRUCTIONS_BYTES - 1);
    oversized.push('中'); // bytes at indices 32767, 32768, 32769
    oversized.push_str("tail");
    std::fs::write(ws.path().join("AGENTS.md"), &oversized).expect("write oversized");

    let provider_big = RecordingProvider::new(vec![vec![ProviderEvent::TextDelta("ok".into())]]);
    let mut s2 = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            yolo: false,
            config: Config::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&provider_big) as Arc<dyn Provider>,
    )
    .await
    .expect("start with oversized AGENTS.md");
    let _ = s2.next_event().await;
    run_prompt_to_completion(&mut s2, "hi").await;
    s2.shutdown().await.expect("shutdown");

    let prompt = &provider_big.prompts()[0];
    assert!(prompt.contains(&format!("[truncated at {MAX_INSTRUCTIONS_BYTES} bytes]")));
    assert!(!prompt.contains("tail"));
}

#[tokio::test]
async fn rejects_invalid_utf8_directory_and_workspace_symlink_escape_instructions() {
    let ws = TempDir::new().expect("workspace");
    let outside = TempDir::new().expect("outside");
    let sessions = TempDir::new().expect("sessions");

    // 1. Invalid UTF-8 file must fail closed
    std::fs::write(ws.path().join("AGENTS.md"), [0xff, 0xfe, 0x00, 0x80]).expect("write binary");
    let err = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            yolo: false,
            config: Config::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        RecordingProvider::new(vec![]),
    )
    .await
    .err()
    .expect("invalid utf-8 must fail");
    assert!(matches!(
        err,
        AgentError::InvalidInstructions {
            label: "AGENTS.md",
            ..
        }
    ));
    std::fs::remove_file(ws.path().join("AGENTS.md")).expect("remove");

    // 2. Directory named AGENTS.md must fail closed
    std::fs::create_dir(ws.path().join("AGENTS.md")).expect("mkdir");
    let err = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            yolo: false,
            config: Config::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        RecordingProvider::new(vec![]),
    )
    .await
    .err()
    .expect("directory must fail");
    assert!(matches!(
        err,
        AgentError::InvalidInstructions {
            label: "AGENTS.md",
            ..
        }
    ));
    std::fs::remove_dir(ws.path().join("AGENTS.md")).expect("rmdir");

    // 3. Symlink escaping workspace boundary (and FIFO on Unix) must fail closed
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let secret_file = outside.path().join("secret.md");
        std::fs::write(&secret_file, "OUTSIDE SECRET").expect("write outside");
        symlink(&secret_file, ws.path().join("AGENTS.md")).expect("symlink");

        let err = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: ws.path().to_path_buf(),
                yolo: false,
                config: Config::default(),
                sessions_dir: Some(sessions.path().to_path_buf()),
                resume_session: None,
                global_instructions_path: None,
            },
            RecordingProvider::new(vec![]),
        )
        .await
        .err()
        .expect("symlink escape must fail");
        let msg = err.to_string();
        assert!(matches!(
            err,
            AgentError::InvalidInstructions {
                label: "AGENTS.md",
                ..
            }
        ));
        assert!(msg.contains("escapes workspace boundary"));
        assert!(!msg.contains(&outside.path().display().to_string()));
        std::fs::remove_file(ws.path().join("AGENTS.md")).expect("unlink");

        // `.oops` symlink directory escaping workspace must also fail closed
        let outside_oops = outside.path().join("oops_dir");
        std::fs::create_dir(&outside_oops).expect("mkdir outside oops");
        std::fs::write(outside_oops.join("AGENTS.md"), "ESCAPED LOCAL").expect("write");
        symlink(&outside_oops, ws.path().join(".oops")).expect("symlink .oops");

        let err = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: ws.path().to_path_buf(),
                yolo: false,
                config: Config::default(),
                sessions_dir: Some(sessions.path().to_path_buf()),
                resume_session: None,
                global_instructions_path: None,
            },
            RecordingProvider::new(vec![]),
        )
        .await
        .err()
        .expect(".oops symlink escape must fail");
        assert!(matches!(
            err,
            AgentError::InvalidInstructions {
                label: ".oops/AGENTS.md",
                ..
            }
        ));
        std::fs::remove_file(ws.path().join(".oops")).expect("unlink .oops");

        // FIFO named AGENTS.md must fail closed without blocking
        let fifo_path = ws.path().join("AGENTS.md");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("mkfifo");
        assert!(status.success());

        let err = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: ws.path().to_path_buf(),
                yolo: false,
                config: Config::default(),
                sessions_dir: Some(sessions.path().to_path_buf()),
                resume_session: None,
                global_instructions_path: None,
            },
            RecordingProvider::new(vec![]),
        )
        .await
        .err()
        .expect("fifo must fail without hanging");
        assert!(matches!(
            err,
            AgentError::InvalidInstructions {
                label: "AGENTS.md",
                ..
            }
        ));
    }
}
