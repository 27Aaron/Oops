use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use oops_agent::llm::{
    CompletionRequest, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
};
use oops_agent::{AgentError, AgentRuntime, SessionConfig, journal_path, list_workspace_files};
use oops_proto::{
    Config, Event, ProviderKind, SessionId, TokenUsage, ToolCallId, ToolKind, TurnId,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::headless::{CtrlCListener, OutputFormat, run_headless_with_session};
use crate::tui::app::{AppState, TranscriptItem};
use crate::tui::slash::{SlashAction, parse_slash_command};
use crate::tui::{run_with_cleanup, switch_session, sync_runtime_config};
use crate::{SessionsCommand, run_sessions_command_in};

static COVERAGE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct CoverageTempDir {
    path: PathBuf,
}

impl CoverageTempDir {
    fn new(prefix: &str) -> Self {
        let seq = COVERAGE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("oops-cov-{prefix}-{pid}-{seq}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create coverage temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CoverageTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn sync_runtime_config_updates_provider_and_model_only_on_config_updated() {
    let mut cfg = SessionConfig {
        workspace_root: PathBuf::from("/tmp/ws"),
        additional_dirs: Vec::new(),
        config: Config::default(),
        cli_overrides: Default::default(),
        sessions_dir: None,
        resume_session: None,
        global_instructions_path: None,
    };

    sync_runtime_config(
        &mut cfg,
        &Event::TurnStarted {
            turn_id: TurnId::parse("t1").expect("turn id"),
        },
    );
    assert_eq!(cfg.config.provider, ProviderKind::OpenaiChat);

    sync_runtime_config(
        &mut cfg,
        &Event::ConfigUpdated {
            provider: ProviderKind::Anthropic,
            model: "claude-opus-4".to_string(),
            reasoning_effort: Some(oops_proto::ReasoningEffort::Medium),
        },
    );
    assert_eq!(cfg.config.provider, ProviderKind::Anthropic);
    assert_eq!(cfg.config.model, "claude-opus-4");
    assert_eq!(
        cfg.config.reasoning_effort,
        Some(oops_proto::ReasoningEffort::Medium)
    );
    assert_eq!(
        cfg.config
            .provider_profiles
            .get(&ProviderKind::Anthropic)
            .map(|p| p.model.as_str()),
        Some("claude-opus-4")
    );
}

#[tokio::test]
async fn switch_session_rejects_corrupted_journal_without_dropping_live_session() {
    let dir = CoverageTempDir::new("corrupt-switch");
    let workspace = dir.path().join("ws");
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(&workspace).expect("mkdir ws");
    fs::create_dir_all(&sessions_dir).expect("mkdir sessions");

    let corrupt_id = SessionId::parse("corrupt-sess").expect("valid id");
    fs::write(
        journal_path(&sessions_dir, &corrupt_id),
        "{not-valid-json\n",
    )
    .expect("write corrupt journal");

    let mut config = SessionConfig {
        workspace_root: workspace,
        additional_dirs: Vec::new(),
        config: Config::default(),
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions_dir),
        resume_session: None,
        global_instructions_path: None,
    };
    let mut session = AgentRuntime::start_session(config.clone())
        .await
        .expect("start session");
    let mut app = AppState::new(
        config.config.provider,
        config.config.model.clone(),
        &config.workspace_root,
        config.config.permission_mode == oops_proto::PermissionMode::Bypass,
    );
    let live_id = session.session_id().clone();
    if let Some(ev) = session.next_event().await {
        app.apply_agent_event(ev);
    }

    switch_session(&mut session, &mut config, &mut app, corrupt_id)
        .await
        .expect("corrupted journal error stays in TUI");
    assert_eq!(session.session_id(), &live_id);
    assert!(matches!(
        app.transcript.last(),
        Some(TranscriptItem::Error(msg)) if msg.contains("corrupt-sess")
    ));

    session.shutdown().await.expect("shutdown live session");
}

#[tokio::test]
async fn index_task_teardown_cancels_and_joins_real_workspace_indexer() {
    let dir = CoverageTempDir::new("index-teardown");
    let workspace = dir.path().join("ws");
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(workspace.join("src")).expect("mkdir src");
    fs::create_dir_all(&sessions_dir).expect("mkdir sessions");
    fs::write(workspace.join("src/lib.rs"), "pub fn ok() {}\n").expect("write lib.rs");

    let config = SessionConfig {
        workspace_root: workspace.clone(),
        additional_dirs: Vec::new(),
        config: Config::default(),
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions_dir),
        resume_session: None,
        global_instructions_path: None,
    };
    let mut session = AgentRuntime::start_session(config)
        .await
        .expect("start session");

    let index_cancel = CancellationToken::new();
    let task_cancel = index_cancel.clone();
    let index_root = workspace.clone();
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    let index_task = tokio::spawn(async move {
        if let Ok(files) = list_workspace_files(&index_root, 100, task_cancel).await {
            let _ = tx.send(files);
        }
    });

    run_with_cleanup(&mut session, &index_cancel, index_task, async |_| {
        if let Ok(files) = (&mut rx).await {
            assert_eq!(files, vec!["src/lib.rs".to_string()]);
        }
        Ok(())
    })
    .await
    .expect("clean teardown succeeds");

    assert!(index_cancel.is_cancelled());
}

struct ScriptedHeadlessProvider {
    step: AtomicUsize,
}

impl Provider for ScriptedHeadlessProvider {
    fn stream_completion<'a>(
        &'a self,
        _request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        let step = self.step.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            match step {
                0 => {
                    let _ = tx
                        .send(ProviderEvent::RetryScheduled {
                            attempt: 1,
                            max_attempts: 3,
                            delay_ms: 500,
                            reason: "HTTP 429 rate limited".to_string(),
                        })
                        .await;
                    let _ = tx
                        .send(ProviderEvent::ThinkingDelta("internal thought".to_string()))
                        .await;
                    let _ = tx
                        .send(ProviderEvent::TextDelta("Step one.".to_string()))
                        .await;
                    let _ = tx
                        .send(ProviderEvent::ToolCall(ToolCallRequest {
                            id: ToolCallId::parse("call-ok").expect("id"),
                            name: "read".to_string(),
                            arguments_json: r#"{"path":"hello.txt"}"#.to_string(),
                        }))
                        .await;
                    let _ = tx
                        .send(ProviderEvent::ToolCall(ToolCallRequest {
                            id: ToolCallId::parse("call-missing").expect("id"),
                            name: "read".to_string(),
                            arguments_json: r#"{"path":"does-not-exist.txt"}"#.to_string(),
                        }))
                        .await;
                    Ok(())
                }
                _ => {
                    let _ = tx
                        .send(ProviderEvent::Usage(TokenUsage {
                            input_tokens: 100,
                            output_tokens: 20,
                            cache_read_tokens: 50,
                            cache_write_tokens: 0,
                        }))
                        .await;
                    let _ = tx
                        .send(ProviderEvent::TextDelta("Final answer.".to_string()))
                        .await;
                    Ok(())
                }
            }
        })
    }
}

struct FailingProvider;

impl Provider for FailingProvider {
    fn stream_completion<'a>(
        &'a self,
        _request: CompletionRequest,
        _tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            Err(AgentError::Provider {
                message: "upstream 500 error".to_string(),
            })
        })
    }
}

#[tokio::test]
async fn run_headless_keeps_stdout_pure_and_returns_expected_exit_codes() {
    let dir = CoverageTempDir::new("headless-purity");
    let workspace = dir.path().join("ws");
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(&workspace).expect("mkdir ws");
    fs::create_dir_all(&sessions_dir).expect("mkdir sessions");
    fs::write(workspace.join("hello.txt"), "world\n").expect("write hello.txt");

    let base_config = SessionConfig {
        workspace_root: workspace.clone(),
        additional_dirs: Vec::new(),
        config: Config::default(),
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions_dir.clone()),
        resume_session: None,
        global_instructions_path: None,
    };

    // 1. Multi-step turn: stdout receives only TextDelta output; retries/tools/errors stay on stderr.
    let provider: Arc<dyn Provider> = Arc::new(ScriptedHeadlessProvider {
        step: AtomicUsize::new(0),
    });
    let session = AgentRuntime::start_session_with_provider(base_config.clone(), provider)
        .await
        .expect("start scripted session");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut ctrl_c = CtrlCListener::disabled();
    let code = run_headless_with_session(
        session,
        "inspect files".to_string(),
        OutputFormat::Text,
        &mut stdout,
        &mut stderr,
        &mut ctrl_c,
    )
    .await
    .expect("headless run succeeds");
    assert_eq!(code, ExitCode::SUCCESS);

    let out_str = String::from_utf8(stdout).expect("utf8 stdout");
    let err_str = String::from_utf8(stderr).expect("utf8 stderr");
    assert_eq!(out_str, "Step one.\nFinal answer.\n");
    assert!(!out_str.contains("[retry"));
    assert!(!out_str.contains("[tool]"));
    assert!(!out_str.contains("internal thought"));
    assert!(!out_str.contains("session:"));
    assert!(err_str.contains("session: "));
    assert!(err_str.contains("[retry 1/3 in 0.5s] HTTP 429 rate limited"));
    assert!(err_str.contains("[tool] read hello.txt"));
    assert!(err_str.contains("[tool error]"));

    // 2. Provider failure returns ExitCode::FAILURE and prints error to stderr only.
    let fail_session =
        AgentRuntime::start_session_with_provider(base_config.clone(), Arc::new(FailingProvider))
            .await
            .expect("start failing session");
    let mut fail_out = Vec::new();
    let mut fail_err = Vec::new();
    let fail_code = run_headless_with_session(
        fail_session,
        "trigger fail".to_string(),
        OutputFormat::Text,
        &mut fail_out,
        &mut fail_err,
        &mut ctrl_c,
    )
    .await
    .expect("failing turn exits cleanly with failure code");
    assert_eq!(fail_code, ExitCode::FAILURE);
    assert!(fail_out.is_empty());
    assert!(String::from_utf8_lossy(&fail_err).contains("upstream 500 error"));

    // 3. Empty prompt returns ExitCode::FAILURE via CommandRejected.
    let empty_session =
        AgentRuntime::start_session_with_provider(base_config, Arc::new(FailingProvider))
            .await
            .expect("start empty-prompt session");
    let mut empty_out = Vec::new();
    let mut empty_err = Vec::new();
    let empty_code = run_headless_with_session(
        empty_session,
        "   ".to_string(),
        OutputFormat::Text,
        &mut empty_out,
        &mut empty_err,
        &mut ctrl_c,
    )
    .await
    .expect("empty prompt exits cleanly with failure code");
    assert_eq!(empty_code, ExitCode::FAILURE);
    assert!(empty_out.is_empty());
    assert!(String::from_utf8_lossy(&empty_err).contains("prompt must not be empty"));
}

#[tokio::test]
async fn run_sessions_command_lists_filters_shows_and_removes_sessions() {
    let dir = CoverageTempDir::new("sessions-cmd");
    let ws_a = dir.path().join("ws-a");
    let ws_b = dir.path().join("ws-b");
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(&ws_a).expect("mkdir ws-a");
    fs::create_dir_all(&ws_b).expect("mkdir ws-b");
    fs::create_dir_all(&sessions_dir).expect("mkdir sessions");

    // Empty listing for workspace and --all.
    let mut buf = Vec::new();
    let code = run_sessions_command_in(&sessions_dir, &ws_a, None, &mut buf)
        .await
        .expect("empty workspace list");
    assert_eq!(code, ExitCode::SUCCESS);
    assert!(String::from_utf8_lossy(&buf).contains("No saved sessions for this workspace"));

    buf.clear();
    let code = run_sessions_command_in(
        &sessions_dir,
        &ws_a,
        Some(SessionsCommand::List { all: true }),
        &mut buf,
    )
    .await
    .expect("empty --all list");
    assert_eq!(code, ExitCode::SUCCESS);
    assert!(String::from_utf8_lossy(&buf).contains("No saved sessions found."));

    // Create one session in ws_a and one in ws_b.
    let mut s_a = AgentRuntime::start_session(SessionConfig {
        workspace_root: ws_a.clone(),
        additional_dirs: Vec::new(),
        config: Config::default(),
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions_dir.clone()),
        resume_session: None,
        global_instructions_path: None,
    })
    .await
    .expect("start ws_a session");
    let id_a = s_a.session_id().clone();
    s_a.shutdown().await.expect("shutdown s_a");

    let mut s_b = AgentRuntime::start_session(SessionConfig {
        workspace_root: ws_b.clone(),
        additional_dirs: Vec::new(),
        config: Config::default(),
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions_dir.clone()),
        resume_session: None,
        global_instructions_path: None,
    })
    .await
    .expect("start ws_b session");
    let id_b = s_b.session_id().clone();
    s_b.shutdown().await.expect("shutdown s_b");

    // Filtered list shows only ws_a; --all shows both.
    buf.clear();
    let code = run_sessions_command_in(&sessions_dir, &ws_a, None, &mut buf)
        .await
        .expect("filtered list");
    assert_eq!(code, ExitCode::SUCCESS);
    let filtered = String::from_utf8(buf).expect("utf8");
    assert!(filtered.contains(id_a.as_str()));
    assert!(!filtered.contains(id_b.as_str()));

    let mut all_buf = Vec::new();
    let code = run_sessions_command_in(
        &sessions_dir,
        &ws_a,
        Some(SessionsCommand::List { all: true }),
        &mut all_buf,
    )
    .await
    .expect("list all");
    assert_eq!(code, ExitCode::SUCCESS);
    let all_out = String::from_utf8(all_buf).expect("utf8");
    assert!(all_out.contains(id_a.as_str()));
    assert!(all_out.contains(id_b.as_str()));

    // Show displays session metadata.
    let mut show_buf = Vec::new();
    let code = run_sessions_command_in(
        &sessions_dir,
        &ws_a,
        Some(SessionsCommand::Show {
            id: id_a.as_str().to_string(),
        }),
        &mut show_buf,
    )
    .await
    .expect("show session");
    assert_eq!(code, ExitCode::SUCCESS);
    let show_out = String::from_utf8(show_buf).expect("utf8");
    assert!(show_out.contains(&format!("session: {id_a}")));
    assert!(show_out.contains("provider: openai_chat"));
    assert!(show_out.contains("turns: 0"));

    // Rm deletes the session and subsequent Show errors.
    let mut rm_buf = Vec::new();
    let code = run_sessions_command_in(
        &sessions_dir,
        &ws_a,
        Some(SessionsCommand::Rm {
            id: id_a.as_str().to_string(),
        }),
        &mut rm_buf,
    )
    .await
    .expect("rm session");
    assert_eq!(code, ExitCode::SUCCESS);
    assert!(String::from_utf8_lossy(&rm_buf).contains(&format!("deleted session {id_a}")));

    let mut missing_buf = Vec::new();
    assert!(
        run_sessions_command_in(
            &sessions_dir,
            &ws_a,
            Some(SessionsCommand::Show {
                id: id_a.as_str().to_string(),
            }),
            &mut missing_buf,
        )
        .await
        .is_err()
    );
}

#[test]
fn slash_parser_covers_invalid_commands_aliases_and_case_insensitivity() {
    assert_eq!(parse_slash_command("plain prompt"), None);
    assert_eq!(parse_slash_command("/HELP"), Some(SlashAction::Help));
    assert_eq!(parse_slash_command("/resume"), Some(SlashAction::Sessions));
    assert_eq!(
        parse_slash_command("/compact"),
        Some(SlashAction::Compact(None))
    );
    assert_eq!(
        parse_slash_command("/COMPACT   keep API paths  "),
        Some(SlashAction::Compact(Some("keep API paths".to_string())))
    );
    assert_eq!(
        parse_slash_command("/provider openai_responses"),
        Some(SlashAction::SwitchProvider {
            provider: ProviderKind::OpenaiResponses,
            model: None,
        })
    );

    assert!(matches!(
        parse_slash_command("/model"),
        Some(SlashAction::Invalid(msg)) if msg.contains("Usage: /model")
    ));
    assert!(matches!(
        parse_slash_command("/model a b"),
        Some(SlashAction::Invalid(msg)) if msg.contains("Usage: /model")
    ));
    assert!(matches!(
        parse_slash_command("/provider unknown_backend"),
        Some(SlashAction::Invalid(msg)) if msg.contains("Unknown provider")
    ));
    assert!(matches!(
        parse_slash_command("/provider unknown_backend gpt-5"),
        Some(SlashAction::Invalid(msg)) if msg.contains("Unknown provider")
    ));
    assert!(matches!(
        parse_slash_command("/provider"),
        Some(SlashAction::Invalid(msg)) if msg.contains("Usage: /provider")
    ));
    assert!(matches!(
        parse_slash_command("/provider anthropic m1 extra"),
        Some(SlashAction::Invalid(msg)) if msg.contains("Usage: /provider")
    ));
    assert_eq!(
        parse_slash_command("/effort high"),
        Some(SlashAction::SwitchEffort(Some(
            oops_proto::ReasoningEffort::High
        )))
    );
    assert_eq!(
        parse_slash_command("/effort off"),
        Some(SlashAction::SwitchEffort(None))
    );
    assert!(matches!(
        parse_slash_command("/effort"),
        Some(SlashAction::Invalid(msg)) if msg.contains("Usage: /effort")
    ));
    assert!(matches!(
        parse_slash_command("/effort turbo"),
        Some(SlashAction::Invalid(msg)) if msg.contains("Unknown reasoning effort")
    ));
    assert!(matches!(
        parse_slash_command("/unknown"),
        Some(SlashAction::Invalid(msg)) if msg.contains("Unknown command `/unknown`")
    ));
}

#[test]
fn tool_output_delta_rolling_tail_evicts_multibyte_utf8_cleanly() {
    let mut app = AppState::new(
        ProviderKind::OpenaiChat,
        "test-model".to_string(),
        Path::new("/tmp/oops-utf8-tail"),
        false,
    );
    let turn_id = TurnId::parse("turn-tail").expect("turn id");
    let call_id = ToolCallId::parse("call-tail").expect("call id");

    app.apply_agent_event(Event::ToolCallStarted {
        turn_id: turn_id.clone(),
        tool_call_id: call_id.clone(),
        tool: ToolKind::Bash,
        summary: "bash: stream utf8".to_string(),
    });

    // Push > 64 KiB of 3-byte CJK and 4-byte emoji characters so eviction lands mid-codepoint.
    let chunk = "你好世界🚀\n".repeat(400);
    for _ in 0..16 {
        app.apply_agent_event(Event::ToolOutputDelta {
            turn_id: turn_id.clone(),
            tool_call_id: call_id.clone(),
            delta: chunk.clone(),
        });
    }
    app.apply_agent_event(Event::ToolOutputDelta {
        turn_id,
        tool_call_id: call_id,
        delta: "FINAL_UTF8_TAIL_🚀".to_string(),
    });

    match app.transcript.last() {
        Some(TranscriptItem::Tool { output, .. }) => {
            assert!(output.len() <= 64 * 1024);
            assert!(output.len() > 60 * 1024);
            assert!(output.ends_with("FINAL_UTF8_TAIL_🚀"));
        }
        other => panic!("expected tool transcript item, got {other:?}"),
    }
}

#[test]
fn tui_initial_prompt_submits_raw_text_and_seeds_history() {
    use oops_proto::Command;

    let mut app = AppState::new(
        ProviderKind::OpenaiChat,
        "test-model".to_string(),
        Path::new("/tmp/oops-initial"),
        false,
    );
    app.apply_agent_event(Event::SessionStarted {
        session_id: SessionId::parse("sess-init").expect("id"),
    });

    assert_eq!(app.submit_initial_prompt("   ".to_string()), None);
    let cmd = app.submit_initial_prompt("/etc/hosts check".to_string());
    assert_eq!(
        cmd,
        Some(Command::SubmitPrompt {
            prompt: "/etc/hosts check".to_string(),
        })
    );
    assert!(app.busy);
    assert!(matches!(
        app.transcript.last(),
        Some(TranscriptItem::User(p)) if p == "/etc/hosts check"
    ));
    assert_eq!(app.submit_initial_prompt("second".to_string()), None);
}

#[test]
fn m1_slash_commands_cover_mode_permissions_exit_status_sources_and_typo_suggestions() {
    use crate::tui::app::AppEffect;
    use oops_proto::{Command, PermissionMode};

    let mut app = AppState::new(
        ProviderKind::Anthropic,
        "claude-sonnet-4".to_string(),
        Path::new("/tmp/oops-m1-slash"),
        false,
    );
    app.config_sources = vec![
        "/home/user/.oops/config.toml".to_string(),
        "/tmp/oops-m1-slash/.oops/config.toml".to_string(),
    ];
    app.loaded_instructions = vec!["/tmp/oops-m1-slash/AGENTS.md".to_string()];
    app.permission_rules
        .allow
        .push("bash(git status)".to_string());
    app.permission_rules.deny.push("bash(rm -rf *)".to_string());

    // `/status` includes active config files and loaded AGENTS.md paths.
    let effects = app.dispatch_prompt("/status".to_string());
    assert!(effects.is_empty());
    let Some(TranscriptItem::Notice(status)) = app.transcript.last() else {
        panic!("expected status notice");
    };
    assert!(status.contains("Config Files     :"));
    assert!(status.contains("/home/user/.oops/config.toml"));
    assert!(status.contains("Instructions     :"));
    assert!(status.contains("AGENTS.md"));

    // `/mode plan` dispatches SwitchPermissionMode.
    assert_eq!(
        app.dispatch_prompt("/mode plan".to_string()),
        vec![AppEffect::SendCommand(Command::SwitchPermissionMode {
            mode: PermissionMode::Plan,
        })]
    );

    // `/permissions` displays active rules; `/permissions deny ...` emits persist effect.
    assert!(app.dispatch_prompt("/permissions".to_string()).is_empty());
    let Some(TranscriptItem::Notice(perms)) = app.transcript.last() else {
        panic!("expected permissions notice");
    };
    assert!(perms.contains("bash(git status)"));
    assert!(perms.contains("bash(rm -rf *)"));

    assert_eq!(
        app.dispatch_prompt("/permissions deny bash(curl *)".to_string()),
        vec![AppEffect::SendCommand(Command::AddPermissionRule {
            bucket: oops_proto::PermissionRuleBucket::Deny,
            rule: "bash(curl *)".to_string(),
        })]
    );

    // `/exit` quits cleanly.
    assert_eq!(
        app.dispatch_prompt("/exit".to_string()),
        vec![AppEffect::Quit]
    );

    // Unknown `/statu` suggests `/status` and does NOT dispatch a prompt to the LLM.
    let bad_effects = app.dispatch_prompt("/statu".to_string());
    assert!(bad_effects.is_empty());
    assert!(!app.busy);
    assert!(matches!(
        app.transcript.last(),
        Some(TranscriptItem::Error(msg)) if msg.contains("Did you mean `/status`")
    ));
}

#[test]
fn plan_command_and_plan_approval_modal_approve_and_revise_flows() {
    use crate::tui::app::AppEffect;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use oops_proto::{Command, PermissionMode, TurnId};

    let mut app = AppState::new(
        ProviderKind::Anthropic,
        "claude-sonnet-4".to_string(),
        Path::new("/tmp/oops-plan-modal"),
        false,
    );

    // `/plan <task>` switches to Plan mode and dispatches prompt.
    let effects = app.dispatch_prompt("/plan design caching layer".to_string());
    assert_eq!(
        effects,
        vec![
            AppEffect::SendCommand(Command::SwitchPermissionMode {
                mode: PermissionMode::Plan,
            }),
            AppEffect::SendCommand(Command::SubmitPrompt {
                prompt: "design caching layer".to_string(),
            }),
        ]
    );
    app.apply_agent_event(Event::PermissionModeUpdated {
        mode: PermissionMode::Plan,
    });
    let turn1 = TurnId::parse("turn-plan-1").unwrap();
    app.apply_agent_event(Event::TurnStarted {
        turn_id: turn1.clone(),
    });
    app.apply_agent_event(Event::TextDelta {
        turn_id: turn1.clone(),
        delta: "## Implementation Plan\n1. Add cache module".to_string(),
    });
    app.apply_agent_event(Event::TurnCompleted {
        turn_id: turn1,
        auto_compacting: false,
    });
    assert_eq!(
        app.modals.active_kind(),
        Some(crate::tui::modals::ModalKind::PlanApproval)
    );

    // `[e]` approves and switches to accept-edits, dispatching execution prompt.
    let exec_effects = app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
    assert!(!app.modals.is_open());
    assert_eq!(exec_effects.len(), 2);
    assert_eq!(
        exec_effects[0],
        AppEffect::SendCommand(Command::SwitchPermissionMode {
            mode: PermissionMode::AcceptEdits,
        })
    );
    assert!(matches!(
        &exec_effects[1],
        AppEffect::SendCommand(Command::SubmitPrompt { prompt }) if prompt.contains("Plan approved")
    ));

    // Revise flow: pressing `r`, typing feedback, and pressing Enter stays in plan mode.
    app.permission_mode = PermissionMode::Plan;
    app.busy = false;
    let turn2 = TurnId::parse("turn-plan-2").unwrap();
    app.apply_agent_event(Event::TurnStarted {
        turn_id: turn2.clone(),
    });
    app.apply_agent_event(Event::TextDelta {
        turn_id: turn2.clone(),
        delta: "## Plan v2".to_string(),
    });
    app.apply_agent_event(Event::TurnCompleted {
        turn_id: turn2,
        auto_compacting: false,
    });
    assert_eq!(
        app.modals.active_kind(),
        Some(crate::tui::modals::ModalKind::PlanApproval)
    );
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE))
            .is_empty()
    );
    app.handle_paste("add unit tests");
    let revise_effects = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.modals.is_open());
    assert_eq!(
        revise_effects,
        vec![AppEffect::SendCommand(Command::SubmitPrompt {
            prompt: "Please revise the plan: add unit tests".to_string(),
        })]
    );
}

#[test]
fn tui_renders_live_todo_task_panel_with_status_icons() {
    use oops_proto::{TodoItem, TodoStatus};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let mut app = AppState::new(
        ProviderKind::Anthropic,
        "claude-sonnet-4".to_string(),
        Path::new("/tmp/oops-todos"),
        false,
    );
    app.apply_agent_event(Event::TodoListUpdated {
        items: vec![
            TodoItem {
                id: "1".to_string(),
                content: "Design schema".to_string(),
                status: TodoStatus::Completed,
            },
            TodoItem {
                id: "2".to_string(),
                content: "Write tests".to_string(),
                status: TodoStatus::InProgress,
            },
            TodoItem {
                id: "3".to_string(),
                content: "Deploy".to_string(),
                status: TodoStatus::Blocked,
            },
        ],
    });

    let mut term = Terminal::new(TestBackend::new(90, 16)).expect("term");
    term.draw(|f| crate::tui::ui::render(f, &mut app))
        .expect("draw");
    let buf = term.backend().buffer();
    let mut rendered = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            rendered.push_str(buf[(x, y)].symbol());
        }
        rendered.push('\n');
    }
    assert!(rendered.contains("Tasks (1/3)"), "rendered:\n{rendered}");
    assert!(rendered.contains("✓ Design schema"));
    assert!(rendered.contains("◐ Write tests"));
    assert!(rendered.contains("✕ Deploy"));
}

#[test]
fn custom_slash_command_expands_arguments_completes_and_shows_source_in_help() {
    use crate::tui::app::AppEffect;
    use crate::tui::custom_commands::{CustomCommandSource, CustomSlashCommand};
    use oops_proto::Command;

    let mut app = AppState::new(
        ProviderKind::Anthropic,
        "claude-sonnet-4".to_string(),
        Path::new("/tmp/oops-custom-cmd"),
        false,
    );
    app.set_custom_commands(vec![CustomSlashCommand {
        slash_name: "/review".to_string(),
        source: CustomCommandSource::Project,
        description: "Review git diff".to_string(),
        template: "Review the diff for $ARGUMENTS and list bugs.".to_string(),
    }]);

    // Typing `/rev` surfaces `/review` in slash completion with `[project]` badge.
    app.handle_paste("/rev");
    let popup = app.completion_popup.as_ref().expect("completion popup");
    assert!(popup.items.iter().any(|i| i.label.starts_with("/review")
        && i.detail.as_deref().is_some_and(|d| d.contains("[project]"))));
    app.composer.clear();

    // `/help` lists custom command with source badge.
    assert!(app.dispatch_prompt("/help".to_string()).is_empty());
    let Some(TranscriptItem::Notice(help)) = app.transcript.last() else {
        panic!("expected help notice");
    };
    assert!(help.contains("Custom commands:"));
    assert!(help.contains("/review"));
    assert!(help.contains("[project]"));

    // `/review HEAD~1` expands `$ARGUMENTS` and submits to the LLM!
    let effects = app.dispatch_prompt("/review HEAD~1".to_string());
    assert_eq!(
        effects,
        vec![AppEffect::SendCommand(Command::SubmitPrompt {
            prompt: "Review the diff for HEAD~1 and list bugs.".to_string(),
        })]
    );
}

#[test]
fn resumed_session_usage_populates_status_and_cost_before_and_after_new_turns() {
    use oops_proto::TokenUsage;

    let mut app = AppState::new(
        ProviderKind::Anthropic,
        "claude-sonnet-4".to_string(),
        Path::new("/tmp/oops-resumed-cost"),
        false,
    );
    app.apply_agent_event(Event::SessionUsageRestored {
        session_usage: TokenUsage {
            input_tokens: 2_000,
            output_tokens: 500,
            cache_read_tokens: 1_000,
            cache_write_tokens: 200,
        },
    });
    assert_eq!(app.session_usage.input_tokens, 2_000);

    assert!(app.dispatch_prompt("/cost".to_string()).is_empty());
    let Some(TranscriptItem::Notice(cost_before)) = app.transcript.last() else {
        panic!("expected cost notice");
    };
    assert!(
        cost_before.contains("2000 in / 500 out"),
        "resumed /cost must show restored session usage: {cost_before}"
    );

    // After a new turn streams usage, /cost shows both live per-model usage and resumed prior delta.
    let turn = TurnId::parse("turn-live").expect("turn");
    app.apply_agent_event(Event::UsageUpdated {
        turn_id: turn,
        step_usage: TokenUsage {
            input_tokens: 300,
            output_tokens: 50,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        },
        session_usage: TokenUsage {
            input_tokens: 2_300,
            output_tokens: 550,
            cache_read_tokens: 1_000,
            cache_write_tokens: 200,
        },
    });
    assert!(app.dispatch_prompt("/cost".to_string()).is_empty());
    let Some(TranscriptItem::Notice(cost_after)) = app.transcript.last() else {
        panic!("expected cost notice");
    };
    assert!(
        cost_after.contains("(resumed prior turns)"),
        "breakdown must account for prior resumed turns: {cost_after}"
    );
    assert!(
        cost_after.contains("2300 in / 550 out"),
        "total must reflect cumulative session usage: {cost_after}"
    );
}
