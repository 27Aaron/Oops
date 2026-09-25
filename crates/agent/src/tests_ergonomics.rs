use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use oops_proto::{
    Command, Config, ConfigLayer, Event, MAX_ALLOWED_TOOL_STEPS, ProtoError, ProviderKind,
    ReasoningEffort, ToolCallId,
};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Provider, ProviderEvent, ProviderFuture, ToolCallRequest};
use crate::{AgentError, AgentRuntime, SessionConfig, load_config_with, tools};

struct ScriptedProvider {
    requests: Mutex<Vec<CompletionRequest>>,
    responses: Mutex<std::collections::VecDeque<Vec<ProviderEvent>>>,
}

impl ScriptedProvider {
    fn new(responses: Vec<Vec<ProviderEvent>>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into()),
        })
    }
}

impl Provider for ScriptedProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        self.requests.lock().expect("lock requests").push(request);
        let events = self
            .responses
            .lock()
            .expect("lock responses")
            .pop_front()
            .unwrap_or_else(|| vec![ProviderEvent::TextDelta("done".to_string())]);
        Box::pin(async move {
            for ev in events {
                let _ = tx.send(ev).await;
            }
            Ok(())
        })
    }
}

#[tokio::test]
async fn reasoning_effort_hot_switch_persists_replays_and_supports_turning_off() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let p1 = ScriptedProvider::new(vec![
        vec![ProviderEvent::TextDelta("step 1".to_string())],
        vec![ProviderEvent::TextDelta("step 2".to_string())],
    ]);
    let cfg = Config {
        provider: ProviderKind::Anthropic,
        model: "claude-sonnet-4".to_string(),
        ..Config::default()
    };

    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: cfg.clone(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&p1) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    handle
        .send(Command::SwitchReasoningEffort {
            effort: Some(ReasoningEffort::High),
        })
        .await
        .expect("switch effort high");
    assert_eq!(
        handle.next_event().await,
        Some(Event::ConfigUpdated {
            provider: ProviderKind::Anthropic,
            model: "claude-sonnet-4".to_string(),
            reasoning_effort: Some(ReasoningEffort::High),
        })
    );

    handle
        .send(Command::SubmitPrompt {
            prompt: "hi".to_string(),
        })
        .await
        .expect("submit 1");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    handle
        .send(Command::SwitchReasoningEffort { effort: None })
        .await
        .expect("switch effort off");
    assert_eq!(
        handle.next_event().await,
        Some(Event::ConfigUpdated {
            provider: ProviderKind::Anthropic,
            model: "claude-sonnet-4".to_string(),
            reasoning_effort: None,
        })
    );

    handle
        .send(Command::SubmitPrompt {
            prompt: "hi again".to_string(),
        })
        .await
        .expect("submit 2");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");

    {
        let seen = p1.requests.lock().expect("seen");
        assert_eq!(seen[0].reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!(seen[1].reasoning_effort, None);
        // Prompt-cache prefix stays byte-identical across effort switches.
        assert_eq!(seen[0].system_prompt, seen[1].system_prompt);
        assert_eq!(seen[0].tools, seen[1].tools);
    }

    // Resume with a config whose default has reasoning_effort = High: journaled `off` must win.
    let mut resume_cfg = cfg;
    resume_cfg.switch_reasoning_effort(Some(ReasoningEffort::High));
    let p2 = ScriptedProvider::new(vec![vec![ProviderEvent::TextDelta("resumed".to_string())]]);
    let mut resumed = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: resume_cfg,
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id),
            global_instructions_path: None,
        },
        Arc::clone(&p2) as Arc<dyn Provider>,
    )
    .await
    .expect("resume session");

    let _ = resumed.next_event().await; // SessionStarted
    let _ = resumed.next_event().await; // SessionHistory
    assert_eq!(
        resumed.next_event().await,
        Some(Event::ConfigUpdated {
            provider: ProviderKind::Anthropic,
            model: "claude-sonnet-4".to_string(),
            reasoning_effort: None,
        })
    );
    resumed
        .send(Command::SubmitPrompt {
            prompt: "after resume".to_string(),
        })
        .await
        .expect("submit resumed");
    while let Some(ev) = resumed.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    resumed.shutdown().await.expect("shutdown resumed");
    assert_eq!(p2.requests.lock().expect("seen2")[0].reasoning_effort, None);
}

#[tokio::test]
async fn edit_replace_all_and_grep_context_and_output_modes_work_end_to_end() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(
        ws.path().join("alpha.txt"),
        "l1\nl2\nfoo target\nl4\nl5\nl6\nfoo target\nl8\n",
    )
    .expect("write alpha");
    std::fs::write(ws.path().join("beta.txt"), "other\nfoo beta\n").expect("write beta");

    let provider = ScriptedProvider::new(vec![
        vec![
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("c-grep-ctx").expect("id"),
                name: "grep".to_string(),
                arguments_json: r#"{"pattern":"foo","path":"alpha.txt","context_lines":1}"#
                    .to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("c-grep-files").expect("id"),
                name: "grep".to_string(),
                arguments_json: r#"{"pattern":"foo","output_mode":"files_with_matches"}"#
                    .to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("c-grep-count").expect("id"),
                name: "grep".to_string(),
                arguments_json: r#"{"pattern":"foo","output_mode":"count"}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("c-grep-bad-ctx").expect("id"),
                name: "grep".to_string(),
                arguments_json: r#"{"pattern":"foo","context_lines":99}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("c-edit-all").expect("id"),
                name: "edit".to_string(),
                arguments_json:
                    r#"{"path":"alpha.txt","old_text":"foo","new_text":"bar","replace_all":true}"#
                        .to_string(),
            }),
        ],
        vec![ProviderEvent::TextDelta("all done".to_string())],
    ]);

    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        provider,
    )
    .await
    .expect("start");
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "search and replace".to_string(),
        })
        .await
        .expect("submit");

    let mut results: HashMap<String, (bool, String)> = HashMap::new();
    while let Some(ev) = handle.next_event().await {
        if let Event::ToolCallCompleted {
            tool_call_id,
            ok,
            output,
            ..
        } = ev
        {
            results.insert(tool_call_id.as_str().to_string(), (ok, output));
        } else if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");

    let (ok_ctx, out_ctx) = &results["c-grep-ctx"];
    assert!(*ok_ctx, "grep ctx failed: {out_ctx}");
    assert!(out_ctx.contains("alpha.txt-2- l2\n"));
    assert!(out_ctx.contains("alpha.txt:3: foo target\n"));
    assert!(out_ctx.contains("alpha.txt-4- l4\n"));
    assert!(out_ctx.contains("--\n"));
    assert!(out_ctx.contains("alpha.txt:7: foo target\n"));

    let (ok_files, out_files) = &results["c-grep-files"];
    assert!(*ok_files);
    assert_eq!(out_files, "alpha.txt\nbeta.txt\n");

    let (ok_count, out_count) = &results["c-grep-count"];
    assert!(*ok_count);
    assert_eq!(out_count, "alpha.txt:2\nbeta.txt:1\n");

    let (ok_bad, out_bad) = &results["c-grep-bad-ctx"];
    assert!(!ok_bad);
    assert!(out_bad.contains("context_lines"));

    let (ok_edit, _) = &results["c-edit-all"];
    assert!(*ok_edit);
    let updated = std::fs::read_to_string(ws.path().join("alpha.txt")).expect("read updated");
    assert_eq!(updated, "l1\nl2\nbar target\nl4\nl5\nl6\nbar target\nl8\n");

    // Verify deterministic 7-tool catalog order remains intact.
    let names: Vec<&str> = tools::catalog().iter().map(|t| t.name).collect();
    assert_eq!(
        names,
        vec![
            "read",
            "ls",
            "glob",
            "grep",
            "write",
            "edit",
            "bash",
            "todo_write",
            "web_fetch",
            "web_search",
            "subagent"
        ]
    );
}

#[tokio::test]
async fn max_tool_steps_is_configurable_validated_and_enforced() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let env = HashMap::from([("OOPS_MAX_TOOL_STEPS", "4")]);
    let cfg = load_config_with(None, ws.path(), |k| env.get(k).map(|v| (*v).to_string()))
        .expect("load config");
    assert_eq!(cfg.max_tool_steps, 4);

    let zero_err = Config::resolve([ConfigLayer {
        max_tool_steps: Some(0),
        ..ConfigLayer::default()
    }]);
    assert!(matches!(
        zero_err,
        Err(ProtoError::InvalidConfig {
            field: "max_tool_steps",
            ..
        })
    ));

    let too_high = Config::resolve([ConfigLayer {
        max_tool_steps: Some(MAX_ALLOWED_TOOL_STEPS + 1),
        ..ConfigLayer::default()
    }]);
    assert!(matches!(
        too_high,
        Err(ProtoError::InvalidConfig {
            field: "max_tool_steps",
            ..
        })
    ));

    let bad_env = HashMap::from([("OOPS_MAX_TOOL_STEPS", "not-a-number")]);
    let err = load_config_with(None, ws.path(), |k| {
        bad_env.get(k).map(|v| (*v).to_string())
    })
    .unwrap_err();
    assert!(matches!(
        err,
        AgentError::ConfigValidation(ProtoError::InvalidConfig {
            field: "max_tool_steps",
            ..
        })
    ));

    // Enforce configured max_tool_steps = 2 on SessionActor.
    let provider = ScriptedProvider::new(vec![
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("step-1").expect("id"),
            name: "ls".to_string(),
            arguments_json: "{}".to_string(),
        })],
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("step-2").expect("id"),
            name: "ls".to_string(),
            arguments_json: "{}".to_string(),
        })],
    ]);
    let small_cfg = Config {
        max_tool_steps: 2,
        ..Config::default()
    };
    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: small_cfg,
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        provider,
    )
    .await
    .expect("start");
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "loop".to_string(),
        })
        .await
        .expect("submit");

    let mut failure = None;
    while let Some(ev) = handle.next_event().await {
        if let Event::TurnFailed { reason, .. } = ev {
            failure = Some(reason);
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");
    assert_eq!(
        failure.as_deref(),
        Some("exceeded maximum tool steps per turn (2)")
    );
}

#[tokio::test]
async fn allow_project_persists_rule_for_next_session_and_mode_switch_preserves_tool_catalog() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use oops_proto::{ApprovalDecision, PermissionMode, ToolCallId};

    use crate::llm::ToolCallRequest;
    use crate::load_config_with;

    struct ScriptedWriteProvider {
        step: AtomicUsize,
        tool_names_per_req: Arc<std::sync::Mutex<Vec<Vec<&'static str>>>>,
    }

    impl Provider for ScriptedWriteProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let names: Vec<&'static str> = request.tools.iter().map(|t| t.name).collect();
            self.tool_names_per_req.lock().expect("lock").push(names);
            let step = self.step.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if step.is_multiple_of(2) {
                    let _ = tx
                        .send(ProviderEvent::ToolCall(ToolCallRequest {
                            id: ToolCallId::parse(format!("call-w-{step}")).expect("id"),
                            name: "write".to_string(),
                            arguments_json: r#"{"path":"notes.txt","content":"persisted\n"}"#
                                .to_string(),
                        }))
                        .await;
                } else {
                    let _ = tx.send(ProviderEvent::TextDelta("done".to_string())).await;
                }
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let tool_names = Arc::new(std::sync::Mutex::new(Vec::new()));

    // Session 1: starts in default mode -> write triggers approval -> user chooses AllowProject.
    let mut s1 = AgentRuntime::start_session_with_provider(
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
        Arc::new(ScriptedWriteProvider {
            step: AtomicUsize::new(0),
            tool_names_per_req: Arc::clone(&tool_names),
        }),
    )
    .await
    .expect("start s1");
    let _ = s1.next_event().await;

    s1.send(Command::SubmitPrompt {
        prompt: "write notes".to_string(),
    })
    .await
    .expect("submit s1");
    let mut saw_approval = false;
    while let Some(ev) = s1.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                saw_approval = true;
                s1.send(Command::ResolveApproval {
                    tool_call_id: request.tool_call_id,
                    decision: ApprovalDecision::AllowProject,
                    feedback: None,
                })
                .await
                .expect("approve project");
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    assert!(saw_approval);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("notes.txt")).expect("read notes"),
        "persisted\n"
    );

    // Switch to Plan mode mid-session: write is blocked at runtime while tool catalog stays identical!
    s1.send(Command::SwitchPermissionMode {
        mode: PermissionMode::Plan,
    })
    .await
    .expect("switch plan");
    assert_eq!(
        s1.next_event().await,
        Some(Event::PermissionModeUpdated {
            mode: PermissionMode::Plan,
        })
    );
    s1.send(Command::SubmitPrompt {
        prompt: "try write in plan".to_string(),
    })
    .await
    .expect("submit plan");
    let mut blocked_in_plan = false;
    while let Some(ev) = s1.next_event().await {
        match ev {
            Event::ApprovalRequested { .. } => panic!("plan mode must deny, not prompt"),
            Event::ToolCallCompleted { ok, output, .. } => {
                assert!(!ok);
                assert!(output.contains("plan (read-only) mode"));
                blocked_in_plan = true;
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    assert!(blocked_in_plan);
    s1.shutdown().await.expect("shutdown s1");

    // Verify tool catalog was identical across default and plan modes.
    {
        let recorded = tool_names.lock().expect("lock");
        assert!(recorded.len() >= 4);
        for names in recorded.iter() {
            assert_eq!(names, &recorded[0]);
        }
    }

    // Session 2: freshly loads `.oops/config.toml` -> `write(notes.txt)` auto-executes without approval!
    let reloaded = load_config_with(None, ws.path(), |_| None).expect("reload repo config");
    assert!(
        reloaded
            .permissions
            .allow
            .iter()
            .any(|r| r == "write(notes.txt)")
    );
    let mut s2 = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: reloaded,
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::new(ScriptedWriteProvider {
            step: AtomicUsize::new(0),
            tool_names_per_req: Arc::new(std::sync::Mutex::new(Vec::new())),
        }),
    )
    .await
    .expect("start s2");
    let _ = s2.next_event().await;
    s2.send(Command::SubmitPrompt {
        prompt: "write notes again".to_string(),
    })
    .await
    .expect("submit s2");
    let mut auto_succeeded = false;
    while let Some(ev) = s2.next_event().await {
        match ev {
            Event::ApprovalRequested { .. } => {
                panic!("persisted project rule must auto-allow write(notes.txt)")
            }
            Event::ToolCallCompleted { ok, .. } => {
                assert!(ok);
                auto_succeeded = true;
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    assert!(auto_succeeded);
    s2.shutdown().await.expect("shutdown s2");
}
