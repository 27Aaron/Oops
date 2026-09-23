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
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call-1").expect("id"),
            name: "read".to_string(),
            arguments_json: r#"{"path":"sample.txt"}"#.to_string(),
        })],
        vec![ProviderEvent::TextDelta("done 1".to_string())],
        vec![ProviderEvent::TextDelta("done 2".to_string())],
    ]);

    let config = Config {
        system_prompt: "Base oops instructions.".to_string(),
        ..Config::default()
    };

    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: config.clone(),
            cli_overrides: Default::default(),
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
            additional_dirs: Vec::new(),
            yolo: false,
            config,
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id),
            global_instructions_path: Some(global_file),
        },
        Arc::clone(&resumed_provider) as Arc<dyn Provider>,
    )
    .await
    .expect("resume session");
    let _ = resumed.next_event().await;
    let _ = resumed.next_event().await;
    run_prompt_to_completion(&mut resumed, "after resume").await;
    resumed.shutdown().await.expect("shutdown resumed");

    assert_eq!(resumed_provider.prompts()[0], seen[0]);
}

#[tokio::test]
async fn skips_missing_instructions_and_truncates_oversized_utf8_cleanly() {
    let ws = TempDir::new().expect("workspace");
    let sessions = TempDir::new().expect("sessions");
    let missing_global = ws.path().join("nonexistent-global.md");

    let provider_empty = RecordingProvider::new(vec![vec![ProviderEvent::TextDelta("ok".into())]]);
    let mut s1 = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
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

    let mut oversized = "a".repeat(MAX_INSTRUCTIONS_BYTES - 1);
    oversized.push('中');
    oversized.push_str("tail");
    std::fs::write(ws.path().join("AGENTS.md"), &oversized).expect("write oversized");

    let provider_big = RecordingProvider::new(vec![vec![ProviderEvent::TextDelta("ok".into())]]);
    let mut s2 = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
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

    std::fs::write(ws.path().join("AGENTS.md"), [0xff, 0xfe, 0x00, 0x80]).expect("write binary");
    let err = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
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

    std::fs::create_dir(ws.path().join("AGENTS.md")).expect("mkdir");
    let err = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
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

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let secret_file = outside.path().join("secret.md");
        std::fs::write(&secret_file, "OUTSIDE SECRET").expect("write outside");
        symlink(&secret_file, ws.path().join("AGENTS.md")).expect("symlink");

        let err = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: ws.path().to_path_buf(),
                additional_dirs: Vec::new(),
                yolo: false,
                config: Config::default(),
                cli_overrides: Default::default(),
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

        let outside_oops = outside.path().join("oops_dir");
        std::fs::create_dir(&outside_oops).expect("mkdir outside oops");
        std::fs::write(outside_oops.join("AGENTS.md"), "ESCAPED LOCAL").expect("write");
        symlink(&outside_oops, ws.path().join(".oops")).expect("symlink .oops");

        let err = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: ws.path().to_path_buf(),
                additional_dirs: Vec::new(),
                yolo: false,
                config: Config::default(),
                cli_overrides: Default::default(),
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

        let fifo_path = ws.path().join("AGENTS.md");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("mkfifo");
        assert!(status.success());

        let err = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: ws.path().to_path_buf(),
                additional_dirs: Vec::new(),
                yolo: false,
                config: Config::default(),
                cli_overrides: Default::default(),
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

#[tokio::test]
async fn loads_subdir_agents_once_in_dynamic_tail_and_strictly_ignores_claude_md() {
    struct RequestCaptureProvider {
        steps: Mutex<Vec<Vec<ProviderEvent>>>,
        requests: Mutex<Vec<CompletionRequest>>,
    }

    impl Provider for RequestCaptureProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            self.requests.lock().expect("lock requests").push(request);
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

    let ws = TempDir::new().expect("workspace");
    let sessions = TempDir::new().expect("sessions");
    let missing_global = ws.path().join("nonexistent-global.md");

    std::fs::write(ws.path().join("AGENTS.md"), "ROOT_AGENTS_RULE\n").expect("root agents");
    std::fs::write(ws.path().join("CLAUDE.md"), "FORBIDDEN_ROOT_CLAUDE_RULE\n")
        .expect("root claude");

    std::fs::create_dir_all(ws.path().join("pkg/sub")).expect("mkdir pkg/sub");
    std::fs::create_dir_all(ws.path().join("pkg/other")).expect("mkdir pkg/other");
    std::fs::write(ws.path().join("pkg/AGENTS.md"), "PKG_AGENTS_RULE\n").expect("pkg agents");
    std::fs::write(ws.path().join("pkg/CLAUDE.md"), "FORBIDDEN_PKG_CLAUDE\n").expect("pkg claude");
    std::fs::write(ws.path().join("pkg/sub/AGENTS.md"), "SUB_AGENTS_RULE\n").expect("sub agents");
    std::fs::write(
        ws.path().join("pkg/sub/CLAUDE.md"),
        "FORBIDDEN_SUB_CLAUDE\n",
    )
    .expect("sub claude");
    std::fs::write(ws.path().join("pkg/other/AGENTS.md"), "OTHER_AGENTS_RULE\n")
        .expect("other agents");
    std::fs::write(ws.path().join("pkg/sub/a.txt"), "file a\n").expect("a.txt");
    std::fs::write(ws.path().join("pkg/sub/b.txt"), "file b\n").expect("b.txt");
    std::fs::write(ws.path().join("pkg/other/c.txt"), "file c\n").expect("c.txt");

    let provider = Arc::new(RequestCaptureProvider {
        steps: Mutex::new(vec![
            vec![ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-1").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"pkg/sub/a.txt"}"#.to_string(),
            })],
            vec![ProviderEvent::TextDelta("read a".to_string())],
            vec![ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-2").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"pkg/sub/b.txt"}"#.to_string(),
            })],
            vec![ProviderEvent::TextDelta("read b".to_string())],
            vec![ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call-3").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"pkg/other/c.txt"}"#.to_string(),
            })],
            vec![ProviderEvent::TextDelta("read c".to_string())],
        ]),
        requests: Mutex::new(Vec::new()),
    });

    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(missing_global),
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");
    let _ = session.next_event().await;

    run_prompt_to_completion(&mut session, "read a").await;
    run_prompt_to_completion(&mut session, "read b").await;
    run_prompt_to_completion(&mut session, "read c").await;
    session.shutdown().await.expect("shutdown");

    let reqs = provider.requests.lock().expect("lock requests");
    assert_eq!(reqs.len(), 6);

    // Static system prompt stays byte-identical across all requests, includes root AGENTS.md,
    // and never contains subdirectory AGENTS.md or any CLAUDE.md.
    let base_prompt = &reqs[0].system_prompt;
    assert!(base_prompt.contains("ROOT_AGENTS_RULE"));
    assert!(!base_prompt.contains("FORBIDDEN_"));
    assert!(!base_prompt.contains("PKG_AGENTS_RULE"));
    assert!(!base_prompt.contains("SUB_AGENTS_RULE"));
    for req in reqs.iter() {
        assert_eq!(&req.system_prompt, base_prompt);
    }

    let tool_outputs: Vec<(&str, &str)> = reqs
        .last()
        .expect("last req")
        .messages
        .iter()
        .filter_map(|m| match m {
            crate::llm::Message::Tool {
                tool_call_id,
                content,
                ..
            } => Some((tool_call_id.as_str(), content.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(tool_outputs.len(), 3);

    // First read in pkg/sub/ injects pkg/AGENTS.md then pkg/sub/AGENTS.md (no CLAUDE.md).
    let call1 = tool_outputs[0].1;
    let pkg_idx = call1.find("PKG_AGENTS_RULE").expect("pkg agents injected");
    let sub_idx = call1.find("SUB_AGENTS_RULE").expect("sub agents injected");
    assert!(pkg_idx < sub_idx);
    assert!(!call1.contains("FORBIDDEN_"));

    // Second read in pkg/sub/ must NOT re-inject either ancestor.
    let call2 = tool_outputs[1].1;
    assert!(!call2.contains("PKG_AGENTS_RULE"));
    assert!(!call2.contains("SUB_AGENTS_RULE"));
    assert!(!call2.contains("FORBIDDEN_"));

    // Read in pkg/other/ injects only pkg/other/AGENTS.md (pkg/AGENTS.md already loaded).
    let call3 = tool_outputs[2].1;
    assert!(call3.contains("OTHER_AGENTS_RULE"));
    assert!(!call3.contains("PKG_AGENTS_RULE"));
    assert!(!call3.contains("FORBIDDEN_"));
}
