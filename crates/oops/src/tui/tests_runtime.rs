use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crossterm::event::{Event as CrosstermEvent, KeyCode, KeyEvent, KeyModifiers};
use oops_agent::llm::{CompletionRequest, Provider, ProviderEvent, ProviderFuture};
use oops_agent::{AgentRuntime, SessionConfig};
use oops_proto::{Config, Event, ProviderKind, TokenUsage};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use crate::tui::TestTerminal;
use crate::tui::app::{AppEffect, AppState, TranscriptItem};
use crate::tui::history;
use crate::tui::runtime::{
    InputDriver, RuntimeContext, TuiPaths, WorkspaceIndexer, execute_app_effects,
    execute_app_effects_with, load_bootstrap, run_session_with_terminal, sync_runtime_config,
};

static RUNTIME_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct RuntimeTempDir {
    path: PathBuf,
}

impl RuntimeTempDir {
    fn new(prefix: &str) -> Self {
        let seq = RUNTIME_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("oops-tui-rt-{prefix}-{pid}-{seq}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create runtime test temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for RuntimeTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn test_session_config(workspace: &Path, sessions_dir: &Path) -> SessionConfig {
    let config = Config {
        provider: ProviderKind::OpenaiChat,
        model: "test-model".to_string(),
        ..Config::default()
    };
    SessionConfig {
        workspace_root: workspace.to_path_buf(),
        additional_dirs: Vec::new(),
        config,
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions_dir.to_path_buf()),
        resume_session: None,
        global_instructions_path: None,
    }
}

struct RecordingProvider {
    seen_prompts: Arc<Mutex<Vec<String>>>,
}

impl Provider for RecordingProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        let seen = Arc::clone(&self.seen_prompts);
        Box::pin(async move {
            if let Some(last_user) = request.messages.iter().rev().find_map(|msg| match msg {
                oops_agent::llm::Message::User { content } => Some(content.clone()),
                _ => None,
            }) {
                seen.lock().expect("lock prompts").push(last_user);
            }
            let _ = tx.send(ProviderEvent::TextDelta("Ack".to_string())).await;
            let _ = tx
                .send(ProviderEvent::Usage(TokenUsage {
                    input_tokens: 10,
                    output_tokens: 2,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }))
                .await;
            Ok(())
        })
    }
}

struct CancelObservingProvider {
    started: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
}

impl Provider for CancelObservingProvider {
    fn stream_completion<'a>(
        &'a self,
        _request: CompletionRequest,
        _tx: mpsc::Sender<ProviderEvent>,
        cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        let started = Arc::clone(&self.started);
        let cancelled = Arc::clone(&self.cancelled);
        Box::pin(async move {
            started.notify_one();
            cancel.cancelled().await;
            cancelled.store(true, Ordering::SeqCst);
            Ok(())
        })
    }
}

#[tokio::test]
async fn runtime_teardown_cancels_indexer_and_shuts_down_session_on_terminal_draw_error() {
    let dir = RuntimeTempDir::new("draw-err");
    let workspace = dir.path().join("ws");
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(workspace.join("src")).expect("mkdir src");
    fs::create_dir_all(&sessions_dir).expect("mkdir sessions");
    fs::write(workspace.join("src/lib.rs"), "pub fn ok() {}\n").expect("write lib.rs");

    let paths = TuiPaths::isolated(&dir.path().join("state"));
    let mut config = test_session_config(&workspace, &sessions_dir);
    let bootstrap = load_bootstrap(&config, &paths).await;
    let mut app = AppState::from_session_config(&config, bootstrap);

    let provider_started = Arc::new(Notify::new());
    let provider_cancelled = Arc::new(AtomicBool::new(false));
    let provider: Arc<dyn Provider> = Arc::new(CancelObservingProvider {
        started: Arc::clone(&provider_started),
        cancelled: Arc::clone(&provider_cancelled),
    });
    let mut session = AgentRuntime::start_session_with_provider(config.clone(), provider)
        .await
        .expect("start session");

    // Arm the draw fault only once the provider stream is guaranteed to be in flight,
    // avoiding any race with asynchronous WorkspaceIndexer draws.
    let fail_draw = Arc::new(AtomicBool::new(false));
    let mut terminal = TestTerminal::new(80, 20)
        .fail_draw_when(Arc::clone(&fail_draw), "simulated terminal draw failure");
    let (input_tx, input_rx) = mpsc::channel(8);
    let mut input = InputDriver::Scripted(input_rx);

    let trigger_task = tokio::spawn({
        let provider_started = Arc::clone(&provider_started);
        async move {
            provider_started.notified().await;
            fail_draw.store(true, Ordering::SeqCst);
            // Sending Resize forces another draw while the provider stream is active.
            let _ = input_tx.send(CrosstermEvent::Resize(90, 22)).await;
            input_tx
        }
    });

    let mut ctx = RuntimeContext {
        session: &mut session,
        config: &mut config,
        app: &mut app,
        terminal: &mut terminal,
        input: &mut input,
        paths: &paths,
    };
    let err = run_session_with_terminal(&mut ctx, Some("run long task".to_string()))
        .await
        .expect_err("draw failure must propagate");

    let _keep_tx = trigger_task.await.expect("trigger task");
    assert!(
        err.to_string().contains("simulated terminal draw failure"),
        "unexpected error: {err:#}"
    );
    assert!(
        provider_cancelled.load(Ordering::SeqCst),
        "real session.shutdown() must cancel in-flight provider turn"
    );
    assert!(terminal.draw_count() >= 2);
}

#[tokio::test]
async fn runtime_skills_command_lists_shows_dispatches_prompt_persists_history_and_handles_closed_channel()
 {
    let dir = RuntimeTempDir::new("skills");
    let workspace = dir.path().join("ws");
    let sessions_dir = dir.path().join("sessions");
    let skill_dir = workspace.join(".oops/skills/release");
    fs::create_dir_all(&skill_dir).expect("mkdir skill");
    fs::create_dir_all(&sessions_dir).expect("mkdir sessions");
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: release\ndescription: Cut a release safely\n---\nRun cargo test before tagging.\n",
    )
    .expect("write SKILL.md");

    let paths = TuiPaths::isolated(&dir.path().join("state"));
    let mut config = test_session_config(&workspace, &sessions_dir);
    let mut app = AppState::from_session_config(&config, load_bootstrap(&config, &paths).await);
    let mut terminal = TestTerminal::new(90, 20);
    let (_tx, rx) = mpsc::channel(4);
    let mut input = InputDriver::Scripted(rx);

    let seen_prompts = Arc::new(Mutex::new(Vec::new()));
    let provider: Arc<dyn Provider> = Arc::new(RecordingProvider {
        seen_prompts: Arc::clone(&seen_prompts),
    });
    let mut session = AgentRuntime::start_session_with_provider(config.clone(), provider)
        .await
        .expect("start session");
    let started = session.next_event().await.expect("SessionStarted");
    app.apply_agent_event(started);

    // 1. `/skills` lists the discovered project skill.
    let list_effects = app.dispatch_prompt("/skills".to_string());
    {
        let mut ctx = RuntimeContext {
            session: &mut session,
            config: &mut config,
            app: &mut app,
            terminal: &mut terminal,
            input: &mut input,
            paths: &paths,
        };
        assert!(
            !execute_app_effects(list_effects, &mut ctx)
                .await
                .expect("skills list")
        );
    }
    assert!(matches!(
        app.transcript().last(),
        Some(TranscriptItem::Notice(msg)) if msg.contains("release") && msg.contains("Cut a release safely")
    ));

    // 2. `/skills show release` prints the SKILL.md body.
    let show_effects = app.dispatch_prompt("/skills show release".to_string());
    {
        let mut ctx = RuntimeContext {
            session: &mut session,
            config: &mut config,
            app: &mut app,
            terminal: &mut terminal,
            input: &mut input,
            paths: &paths,
        };
        assert!(
            !execute_app_effects(show_effects, &mut ctx)
                .await
                .expect("skills show")
        );
    }
    assert!(matches!(
        app.transcript().last(),
        Some(TranscriptItem::Notice(msg)) if msg.contains("Run cargo test before tagging.")
    ));

    // 3. `/skills release cut v0.2.0` dispatches prompt through standard SendCommand path AND persists history.
    let run_effects = app.dispatch_prompt("/skills release cut v0.2.0".to_string());
    {
        let mut ctx = RuntimeContext {
            session: &mut session,
            config: &mut config,
            app: &mut app,
            terminal: &mut terminal,
            input: &mut input,
            paths: &paths,
        };
        assert!(
            !execute_app_effects(run_effects, &mut ctx)
                .await
                .expect("skills run")
        );
    }

    // Drain events until TurnCompleted.
    while let Some(ev) = session.next_event().await {
        let done = matches!(ev, Event::TurnCompleted { .. });
        app.apply_agent_event(ev);
        if done {
            break;
        }
    }
    let prompts = seen_prompts.lock().expect("lock").clone();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("Run cargo test before tagging."));
    assert!(prompts[0].contains("cut v0.2.0"));

    let history_path = paths.history_path.as_ref().expect("history path");
    let persisted = history::load_history(history_path, 20);
    assert_eq!(
        persisted.len(),
        1,
        "skill follow-up prompt must persist to history via standard SendCommand path"
    );
    assert!(persisted[0].contains("Run cargo test before tagging."));

    // 4. Closed session channel exits cleanly (`Ok(true)`) instead of aborting with an error.
    session.shutdown().await.expect("shutdown session");
    let closed_effects = app.dispatch_prompt("/skills release after close".to_string());
    let should_exit = {
        let mut ctx = RuntimeContext {
            session: &mut session,
            config: &mut config,
            app: &mut app,
            terminal: &mut terminal,
            input: &mut input,
            paths: &paths,
        };
        execute_app_effects(closed_effects, &mut ctx)
            .await
            .expect("closed channel must return Ok(true), not Err")
    };
    assert!(should_exit);
}

#[tokio::test]
async fn runtime_memory_and_permissions_effects_persist_and_update_live_session() {
    let dir = RuntimeTempDir::new("memory-perms");
    let workspace = dir.path().join("ws");
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(&workspace).expect("mkdir ws");
    fs::create_dir_all(&sessions_dir).expect("mkdir sessions");

    let paths = TuiPaths::isolated(&dir.path().join("state"));
    let mut config = test_session_config(&workspace, &sessions_dir);
    let mut app = AppState::from_session_config(&config, load_bootstrap(&config, &paths).await);
    let mut terminal = TestTerminal::new(90, 20);
    let (_tx, rx) = mpsc::channel(4);
    let mut input = InputDriver::Scripted(rx);

    let provider: Arc<dyn Provider> = Arc::new(RecordingProvider {
        seen_prompts: Arc::new(Mutex::new(Vec::new())),
    });
    let mut session = AgentRuntime::start_session_with_provider(config.clone(), provider)
        .await
        .expect("start session");
    app.apply_agent_event(session.next_event().await.expect("started"));

    // Memory CRUD through typed MemoryAction + isolated TuiPaths.
    for (cmd, expected) in [
        (
            "/memory add arch prefer deep modules",
            "Saved project memory `arch`",
        ),
        ("/memory list", "arch"),
        ("/memory show arch", "prefer deep modules"),
        ("/memory delete arch", "Deleted project memory `arch`"),
        ("/memory clear", "Cleared 0 project memory entries."),
    ] {
        let effects = app.dispatch_prompt(cmd.to_string());
        {
            let mut ctx = RuntimeContext {
                session: &mut session,
                config: &mut config,
                app: &mut app,
                terminal: &mut terminal,
                input: &mut input,
                paths: &paths,
            };
            assert!(
                !execute_app_effects(effects, &mut ctx)
                    .await
                    .expect("memory effect")
            );
        }
        assert!(
            matches!(
                app.transcript().last(),
                Some(TranscriptItem::Notice(msg)) if msg.contains(expected)
            ),
            "expected notice containing {expected:?} for {cmd}, got {:?}",
            app.transcript().last()
        );
    }

    // `/permissions allow bash(cargo check)` routes via Command::AddPermissionRule into live session.
    let perm_effects = app.dispatch_prompt("/permissions allow bash(cargo check)".to_string());
    {
        let mut ctx = RuntimeContext {
            session: &mut session,
            config: &mut config,
            app: &mut app,
            terminal: &mut terminal,
            input: &mut input,
            paths: &paths,
        };
        assert!(
            !execute_app_effects(perm_effects, &mut ctx)
                .await
                .expect("permissions effect")
        );
    }

    let mut saw_rules_updated = false;
    for _ in 0..4 {
        let ev = session.next_event().await.expect("permission event");
        sync_runtime_config(&mut config, &ev);
        let is_rules = matches!(ev, Event::PermissionRulesUpdated { .. });
        app.apply_agent_event(ev);
        if is_rules {
            saw_rules_updated = true;
            break;
        }
    }
    assert!(saw_rules_updated);
    assert!(
        app.permission_rules()
            .allow
            .iter()
            .any(|r| r == "bash(cargo check)")
    );
    assert!(
        config
            .config
            .permissions
            .allow
            .iter()
            .any(|r| r == "bash(cargo check)")
    );
    let project_cfg =
        fs::read_to_string(workspace.join(".oops/config.toml")).expect("read project config");
    assert!(project_cfg.contains("bash(cargo check)"));

    session.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn runtime_copy_redraw_clear_switch_and_indexer_shutdown_work_end_to_end() {
    let dir = RuntimeTempDir::new("effects-swap");
    let workspace = dir.path().join("ws");
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(workspace.join("src")).expect("mkdir src");
    fs::create_dir_all(&sessions_dir).expect("mkdir sessions");
    fs::write(workspace.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");

    let paths = TuiPaths::isolated(&dir.path().join("state"));
    let mut config = test_session_config(&workspace, &sessions_dir);
    let mut app = AppState::from_session_config(&config, load_bootstrap(&config, &paths).await);
    let mut terminal = TestTerminal::new(90, 20);
    let (_tx, rx) = mpsc::channel(4);
    let mut input = InputDriver::Scripted(rx);

    let provider: Arc<dyn Provider> = Arc::new(RecordingProvider {
        seen_prompts: Arc::new(Mutex::new(Vec::new())),
    });
    let mut session =
        AgentRuntime::start_session_with_provider(config.clone(), Arc::clone(&provider))
            .await
            .expect("start session 1");
    let first_id = session.session_id().clone();
    app.apply_agent_event(session.next_event().await.expect("started 1"));

    // Verify WorkspaceIndexer scans real workspace and shuts down cleanly.
    let mut indexer = WorkspaceIndexer::new(workspace.clone());
    let indexed = indexer.rx.recv().await.expect("indexed files");
    assert!(indexed.contains(&"src/main.rs".to_string()));
    indexer.shutdown().await;

    // Verify OSC 52 CopyToClipboard + Redraw write to TestTerminal.
    let copy_and_redraw = vec![
        AppEffect::CopyToClipboard {
            label: "snippet".to_string(),
            content: "hello clipboard".to_string(),
        },
        AppEffect::Redraw,
    ];
    {
        let mut ctx = RuntimeContext {
            session: &mut session,
            config: &mut config,
            app: &mut app,
            terminal: &mut terminal,
            input: &mut input,
            paths: &paths,
        };
        assert!(
            !execute_app_effects(copy_and_redraw, &mut ctx)
                .await
                .expect("copy + redraw")
        );
    }
    assert_eq!(terminal.escapes().len(), 1);
    let esc_str = String::from_utf8_lossy(&terminal.escapes()[0]);
    assert!(esc_str.starts_with("\x1b]52;c;"));
    assert_eq!(terminal.clear_count(), 1);

    // Verify ClearSession and SwitchSession hot-swap via execute_app_effects_with.
    let start_with_mock = |cfg: SessionConfig| {
        let p = Arc::clone(&provider);
        async move { AgentRuntime::start_session_with_provider(cfg, p).await }
    };
    {
        let mut ctx = RuntimeContext {
            session: &mut session,
            config: &mut config,
            app: &mut app,
            terminal: &mut terminal,
            input: &mut input,
            paths: &paths,
        };
        assert!(
            !execute_app_effects_with(vec![AppEffect::ClearSession], &mut ctx, start_with_mock)
                .await
                .expect("clear session")
        );
    }
    let second_id = session.session_id().clone();
    assert_ne!(first_id, second_id);

    {
        let mut ctx = RuntimeContext {
            session: &mut session,
            config: &mut config,
            app: &mut app,
            terminal: &mut terminal,
            input: &mut input,
            paths: &paths,
        };
        assert!(
            !execute_app_effects_with(
                vec![AppEffect::SwitchSession(first_id.clone())],
                &mut ctx,
                start_with_mock,
            )
            .await
            .expect("switch session back")
        );
    }
    assert_eq!(session.session_id(), &first_id);

    // Verify full render through TestTerminal works cleanly with Ctrl+C exit.
    let (quit_tx, quit_rx) = mpsc::channel(4);
    quit_tx
        .send(CrosstermEvent::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )))
        .await
        .expect("send ctrl+c");
    let mut quit_input = InputDriver::Scripted(quit_rx);
    {
        let mut ctx = RuntimeContext {
            session: &mut session,
            config: &mut config,
            app: &mut app,
            terminal: &mut terminal,
            input: &mut quit_input,
            paths: &paths,
        };
        run_session_with_terminal(&mut ctx, None)
            .await
            .expect("clean exit on Ctrl+C");
    }
    assert!(terminal.screen_text().contains("Oops"));
}
