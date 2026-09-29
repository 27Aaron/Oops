use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::bail;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_agent::llm::{CompletionRequest, Provider, ProviderEvent, ProviderFuture};
use oops_agent::{AgentError, AgentRuntime, SessionConfig};
use oops_proto::{
    ApprovalDecision, ApprovalRequest, Command, Config, Event, ProviderKind, SessionId, ToolCallId,
    ToolKind, TurnId,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use crate::tui::app::{AppEffect, AppState, TranscriptItem};
use crate::tui::{
    clear_session, replace_session_with, run_with_cleanup, switch_session, ui,
    write_terminal_restore,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestTempDir {
    path: PathBuf,
}

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("oops-tui-test-{prefix}-{pid}-{seq}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create test temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct StaticReplyProvider(String);

impl Provider for StaticReplyProvider {
    fn stream_completion<'a>(
        &'a self,
        _request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        let reply = self.0.clone();
        Box::pin(async move {
            let _ = tx.send(ProviderEvent::TextDelta(reply)).await;
            Ok(())
        })
    }
}

fn test_session_config(workspace: &Path, sessions_dir: &Path) -> SessionConfig {
    SessionConfig {
        workspace_root: workspace.to_path_buf(),
        additional_dirs: Vec::new(),
        config: Config::default(),
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions_dir.to_path_buf()),
        resume_session: None,
        global_instructions_path: None,
    }
}

fn test_app(config: &SessionConfig) -> AppState {
    AppState::new(
        config.config.provider,
        config.config.model.clone(),
        &config.workspace_root,
        config.config.permission_mode == oops_proto::PermissionMode::Bypass,
    )
}

#[tokio::test]
async fn switch_session_failure_preserves_live_session_and_records_error() {
    let dir = TestTempDir::new("switch-err");
    let workspace = dir.path().join("ws");
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(&workspace).expect("create workspace");
    fs::create_dir_all(&sessions_dir).expect("create sessions dir");

    let mut config = test_session_config(&workspace, &sessions_dir);
    let provider: Arc<dyn Provider> = Arc::new(StaticReplyProvider("still alive".to_string()));
    let mut session = AgentRuntime::start_session_with_provider(config.clone(), provider)
        .await
        .expect("start initial session");
    let mut app = test_app(&config);

    let first_event = session.next_event().await.expect("session started");
    let original_id = session.session_id().clone();
    app.apply_agent_event(first_event);

    let missing_id = SessionId::parse("missing-session").expect("valid id");
    switch_session(&mut session, &mut config, &mut app, missing_id.clone())
        .await
        .expect("failed switch should stay inside TUI");

    assert_eq!(session.session_id(), &original_id);
    assert_eq!(config.resume_session, None);
    assert!(matches!(
        app.transcript().last(),
        Some(TranscriptItem::Error(msg)) if msg.contains("failed to switch to session missing-session")
    ));

    session
        .send(Command::SubmitPrompt {
            prompt: "ping".to_string(),
        })
        .await
        .expect("live session still accepts commands");

    let mut saw_reply = false;
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::TextDelta { delta, .. } if delta == "still alive" => saw_reply = true,
            Event::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    assert!(saw_reply, "original live session should complete turns");

    session.shutdown().await.expect("shutdown original session");
}

#[tokio::test]
async fn clear_session_failure_preserves_live_session_and_records_error() {
    let dir = TestTempDir::new("clear-err");
    let workspace = dir.path().join("ws");
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(&workspace).expect("create workspace");
    fs::create_dir_all(&sessions_dir).expect("create sessions dir");

    let mut config = test_session_config(&workspace, &sessions_dir);
    let provider: Arc<dyn Provider> = Arc::new(StaticReplyProvider("ok".to_string()));
    let mut session = AgentRuntime::start_session_with_provider(config.clone(), provider)
        .await
        .expect("start initial session");
    let mut app = test_app(&config);
    let original_id = session.session_id().clone();
    if let Some(ev) = session.next_event().await {
        app.apply_agent_event(ev);
    }

    // Break AGENTS.md with invalid UTF-8 so starting a fresh session fails.
    fs::write(workspace.join("AGENTS.md"), [0xff, 0xfe, 0xfd]).expect("write invalid AGENTS.md");

    clear_session(&mut session, &mut config, &mut app)
        .await
        .expect("failed clear should stay inside TUI");

    assert_eq!(session.session_id(), &original_id);
    assert!(matches!(
        app.transcript().last(),
        Some(TranscriptItem::Error(msg)) if msg.contains("failed to start new session")
    ));
    session
        .send(Command::SubmitPrompt {
            prompt: "still works".to_string(),
        })
        .await
        .expect("existing session remains alive after failed clear");

    session.shutdown().await.expect("shutdown session");
}

#[tokio::test]
async fn clear_and_switch_session_replace_session_cleanly_on_success() {
    let dir = TestTempDir::new("replace-ok");
    let workspace = dir.path().join("ws");
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(&workspace).expect("create workspace");
    fs::create_dir_all(&sessions_dir).expect("create sessions dir");

    let mut config = test_session_config(&workspace, &sessions_dir);
    let mut session = AgentRuntime::start_session(config.clone())
        .await
        .expect("start session 1");
    let mut app = test_app(&config);
    let id1 = session.session_id().clone();
    if let Some(ev) = session.next_event().await {
        app.apply_agent_event(ev);
    }

    clear_session(&mut session, &mut config, &mut app)
        .await
        .expect("clear session succeeds");
    let id2 = session.session_id().clone();
    assert_ne!(id1, id2);
    assert_eq!(config.resume_session, None);
    assert!(matches!(
        app.transcript().last(),
        Some(TranscriptItem::Notice(msg)) if msg.contains("Started a fresh session")
    ));

    // Switching to the already-active session emits a notice without restarting.
    switch_session(&mut session, &mut config, &mut app, id2.clone())
        .await
        .expect("same-session switch is a no-op");
    assert_eq!(session.session_id(), &id2);
    assert!(matches!(
        app.transcript().last(),
        Some(TranscriptItem::Notice(msg)) if msg.contains("Already viewing session")
    ));

    // Switching back to the first persisted session succeeds.
    switch_session(&mut session, &mut config, &mut app, id1.clone())
        .await
        .expect("switch back to session 1");
    assert_eq!(session.session_id(), &id1);
    assert_eq!(config.resume_session.as_ref(), Some(&id1));

    // Verify helper handles provider override errors without tearing down the live session.
    let before = session.session_id().clone();
    replace_session_with(
        &mut session,
        &mut config,
        &mut app,
        None,
        None,
        "failed to switch",
        |_| async {
            Err(AgentError::Provider {
                message: "simulated failure".to_string(),
            })
        },
    )
    .await
    .expect("injected start error stays inside TUI");
    assert_eq!(session.session_id(), &before);
    assert!(matches!(
        app.transcript().last(),
        Some(TranscriptItem::Error(msg)) if msg.contains("simulated failure")
    ));
    assert_eq!(app.provider().as_str(), "openai_chat");
    assert_eq!(config.config.provider, ProviderKind::OpenaiChat);

    session.shutdown().await.expect("shutdown final session");
}

#[test]
fn approval_modal_ignores_ctrl_alt_and_super_chords_but_accepts_plain_and_shift() {
    let mut app = AppState::new(
        ProviderKind::OpenaiChat,
        "test-model".to_string(),
        Path::new("/tmp/oops-approval-mod"),
        false,
    );
    let turn_id = TurnId::parse("turn-mod").expect("turn id");
    let call_id = ToolCallId::parse("call-mod").expect("call id");

    app.apply_agent_event(Event::ApprovalRequested {
        turn_id: turn_id.clone(),
        request: ApprovalRequest {
            tool_call_id: call_id.clone(),
            tool: ToolKind::Bash,
            summary: "bash: cargo test".to_string(),
            diff_preview: None,
            command: Some("cargo test".to_string()),
        },
    });

    for modifiers in [
        KeyModifiers::CONTROL,
        KeyModifiers::ALT,
        KeyModifiers::SUPER,
    ] {
        for ch in ['a', 'A', 'y', 'Y', 's', 'S', 'd', 'D', 'n', 'N', 'r', 'R'] {
            let effects = app.handle_key(KeyEvent::new(KeyCode::Char(ch), modifiers));
            assert!(
                effects.is_empty(),
                "modified key {modifiers:?}+{ch} must not resolve approval"
            );
            assert!(
                app.modals().is_approval(),
                "approval modal must remain open"
            );
            assert!(app.modals().active_feedback_text().is_none());
        }
        assert!(
            app.handle_key(KeyEvent::new(KeyCode::Esc, modifiers))
                .is_empty()
        );
        assert!(app.modals().is_approval());
    }

    // Shift+A (uppercase) still resolves AllowOnce.
    let allow_once = app.handle_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT));
    assert_eq!(
        allow_once,
        vec![AppEffect::SendCommand(Command::ResolveApproval {
            tool_call_id: call_id,
            decision: ApprovalDecision::AllowOnce,
            feedback: None,
        })]
    );
    assert!(!app.modals().is_open());

    // Plain 's' still resolves AllowSession.
    let call_id_2 = ToolCallId::parse("call-mod-2").expect("call id 2");
    app.apply_agent_event(Event::ApprovalRequested {
        turn_id,
        request: ApprovalRequest {
            tool_call_id: call_id_2.clone(),
            tool: ToolKind::Write,
            summary: "write out.txt".to_string(),
            diff_preview: None,
            command: None,
        },
    });
    let allow_session = app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
    assert_eq!(
        allow_session,
        vec![AppEffect::SendCommand(Command::ResolveApproval {
            tool_call_id: call_id_2,
            decision: ApprovalDecision::AllowSession,
            feedback: None,
        })]
    );
    assert!(!app.modals().is_open());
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
async fn run_with_cleanup_cancels_index_task_and_shuts_down_session_on_error() {
    let dir = TestTempDir::new("cleanup-err");
    let workspace = dir.path().join("ws");
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(&workspace).expect("create workspace");
    fs::create_dir_all(&sessions_dir).expect("create sessions dir");

    let provider_started = Arc::new(Notify::new());
    let provider_cancelled = Arc::new(AtomicBool::new(false));
    let provider: Arc<dyn Provider> = Arc::new(CancelObservingProvider {
        started: Arc::clone(&provider_started),
        cancelled: Arc::clone(&provider_cancelled),
    });
    let config = test_session_config(&workspace, &sessions_dir);
    let mut session = AgentRuntime::start_session_with_provider(config, provider)
        .await
        .expect("start session");

    let index_cancel = CancellationToken::new();
    let index_finished = Arc::new(AtomicBool::new(false));
    let task_cancel = index_cancel.clone();
    let task_finished = Arc::clone(&index_finished);
    let index_task = tokio::spawn(async move {
        task_cancel.cancelled().await;
        task_finished.store(true, Ordering::SeqCst);
    });

    let err = run_with_cleanup(&mut session, &index_cancel, index_task, async |session| {
        let _ = session.next_event().await;
        session
            .send(Command::SubmitPrompt {
                prompt: "in flight".to_string(),
            })
            .await?;
        provider_started.notified().await;
        bail!("simulated terminal draw failure");
    })
    .await
    .expect_err("inner error must propagate");

    assert!(err.to_string().contains("simulated terminal draw failure"));
    assert!(index_cancel.is_cancelled());
    assert!(index_finished.load(Ordering::SeqCst));
    assert!(provider_cancelled.load(Ordering::SeqCst));
}

#[test]
fn panic_terminal_restore_emits_disable_paste_leave_alt_screen_and_show_cursor() {
    let mut buf = Vec::new();
    write_terminal_restore(&mut buf).expect("write restore sequence");
    let seq = String::from_utf8(buf).expect("valid utf8 escape sequences");
    assert!(
        seq.contains("\x1b[?1000l"),
        "expected DisableMouseCapture in {seq:?}"
    );
    assert!(
        seq.contains("\x1b[?2004l"),
        "expected DisableBracketedPaste in {seq:?}"
    );
    assert!(
        seq.contains("\x1b[?1049l"),
        "expected LeaveAlternateScreen in {seq:?}"
    );
    assert!(
        seq.contains("\x1b[?25h"),
        "expected cursor::Show in {seq:?}"
    );
}

fn render_to_string(app: &mut AppState, width: u16, height: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    term.draw(|frame| ui::render(frame, app)).expect("draw");
    let buf = term.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        let mut x = 0u16;
        while x < buf.area.width {
            let sym = buf[(x, y)].symbol();
            out.push_str(sym);
            let step = unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
            x = x.saturating_add(step);
        }
        out.push('\n');
    }
    out
}

#[test]
fn multiline_errors_split_onto_separate_rows_and_tabs_expand_in_output_and_diffs() {
    let mut app = AppState::new(
        ProviderKind::OpenaiChat,
        "test-model".to_string(),
        Path::new("/tmp/oops-render"),
        false,
    );
    let turn_id = TurnId::parse("turn-render").expect("turn id");
    let call_id = ToolCallId::parse("call-tab").expect("call id");

    app.push_error("first error line\nsecond error line".to_string());
    app.apply_agent_event(Event::ToolCallStarted {
        turn_id: turn_id.clone(),
        tool_call_id: call_id.clone(),
        tool: ToolKind::Read,
        summary: "read Makefile".to_string(),
    });
    app.apply_agent_event(Event::ToolCallCompleted {
        turn_id: turn_id.clone(),
        tool_call_id: call_id,
        tool: ToolKind::Read,
        ok: false,
        output: "build:\n\tcargo test".to_string(),
    });

    let rendered = render_to_string(&mut app, 80, 24);
    assert!(rendered.contains("Error: first error line"));
    assert!(
        !rendered.contains("first error linesecond error line"),
        "multiline error must not concatenate:\n{rendered}"
    );
    assert!(
        rendered.lines().any(|l| l.trim() == "second error line"),
        "second error line must appear on its own row:\n{rendered}"
    );
    assert!(
        rendered.contains("      cargo test"),
        "tab in tool output must expand to spaces:\n{rendered}"
    );

    // Tab indentation is also preserved in approval modal diff previews.
    app.apply_agent_event(Event::ApprovalRequested {
        turn_id,
        request: ApprovalRequest {
            tool_call_id: ToolCallId::parse("call-diff").expect("call id"),
            tool: ToolKind::Edit,
            summary: "edit Makefile".to_string(),
            diff_preview: Some("-\told_cmd\n+\t\tnew_cmd\n".to_string()),
            command: None,
        },
    });
    let modal_rendered = render_to_string(&mut app, 80, 20);
    assert!(
        modal_rendered.contains("-    old_cmd"),
        "single tab in diff must expand:\n{modal_rendered}"
    );
    assert!(
        modal_rendered.contains("+        new_cmd"),
        "double tab in diff must expand:\n{modal_rendered}"
    );
}

#[test]
fn bracketed_paste_is_ignored_while_sessions_modal_is_open() {
    let mut app = AppState::new(
        ProviderKind::OpenaiChat,
        "test-model".to_string(),
        Path::new("/tmp/oops-paste-modal"),
        false,
    );
    app.set_workspace_files(vec!["Cargo.toml".to_string()]);
    app.open_sessions_modal(vec![oops_agent::SessionSummary {
        session_id: SessionId::parse("sess-modal").expect("id"),
        provider: Some(ProviderKind::OpenaiChat),
        model: "test-model".to_string(),
        workspace_root: None,
        created_at_epoch_secs: None,
        updated_at_epoch_secs: 100,
        completed_turns: 1,
        first_prompt: Some("hello".to_string()),
    }]);
    assert_eq!(
        app.modals().active_kind(),
        Some(crate::tui::modals::ModalKind::Sessions)
    );

    app.handle_paste("@Cargo.toml leaked paste");
    assert!(app.composer().text().is_empty());
    assert!(app.completion_popup().is_none());
}

#[test]
fn context_compacted_clears_stale_step_usage_from_status_bar() {
    let mut app = AppState::new(
        ProviderKind::OpenaiChat,
        "test-model".to_string(),
        Path::new("/tmp/oops-compact-usage"),
        false,
    );
    app.apply_agent_event(Event::UsageUpdated {
        turn_id: TurnId::parse("turn-u").expect("turn id"),
        step_usage: oops_proto::TokenUsage {
            input_tokens: 120_000,
            output_tokens: 500,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        },
        session_usage: oops_proto::TokenUsage::default(),
    });
    let before = render_to_string(&mut app, 100, 12);
    assert!(before.contains("ctx 120.5k"));

    app.apply_agent_event(Event::ContextCompacted {
        summary: "compacted summary".to_string(),
    });
    assert!(app.latest_step_usage().is_none());
    let after = render_to_string(&mut app, 100, 12);
    assert!(
        !after.contains("ctx 120.5k"),
        "stale pre-compaction context usage remained in status bar:\n{after}"
    );
}

#[test]
fn mention_popup_scans_backward_for_active_boundary_at_in_same_token() {
    let mut app = AppState::new(
        ProviderKind::OpenaiChat,
        "test-model".to_string(),
        Path::new("/tmp/oops-mentions-back"),
        false,
    );
    app.set_workspace_files(vec![
        "Cargo.toml".to_string(),
        "crates/oops/src/main.rs".to_string(),
    ]);

    app.handle_paste("(@Cargo.toml,@main");
    let popup = app
        .completion_popup()
        .expect("second @ after comma opens popup");
    assert_eq!(popup.query, "main");
    assert_eq!(
        popup.selected_item().map(|i| i.label.as_str()),
        Some("@crates/oops/src/main.rs")
    );

    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .is_empty()
    );
    assert_eq!(
        app.composer().text(),
        "(@Cargo.toml,@crates/oops/src/main.rs "
    );

    // Email address followed by comma and boundary @ also triggers completion.
    app.clear_composer();
    app.handle_paste("dev@example.com,(@Cargo");
    let popup = app
        .completion_popup()
        .expect("boundary @ after email in same token opens popup");
    assert_eq!(popup.query, "Cargo");
    assert_eq!(
        popup.selected_item().map(|i| i.label.as_str()),
        Some("@Cargo.toml")
    );

    // Non-boundary @ nearest cursor (email after a valid @) does not open popup.
    app.clear_composer();
    app.handle_paste("(@Cargo.toml,dev@example");
    assert!(app.completion_popup().is_none());
}

#[test]
fn approval_feedback_mode_horizontally_scrolls_long_ascii_and_cjk_input() {
    let mut app = AppState::new(
        ProviderKind::OpenaiChat,
        "test-model".to_string(),
        Path::new("/tmp/oops-fb-scroll"),
        false,
    );
    app.apply_agent_event(Event::ApprovalRequested {
        turn_id: TurnId::parse("turn-fb").expect("turn id"),
        request: ApprovalRequest {
            tool_call_id: ToolCallId::parse("call-fb").expect("call id"),
            tool: ToolKind::Bash,
            summary: "bash: rm -rf build".to_string(),
            diff_preview: None,
            command: Some("rm -rf build".to_string()),
        },
    });
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    app.handle_paste(&format!("{}TAIL_VISIBLE_END", "prefix-padding-".repeat(8)));

    let rendered = render_to_string(&mut app, 70, 16);
    assert!(
        rendered.contains("TAIL_VISIBLE_END"),
        "tail of long denial feedback must scroll into view:\n{rendered}"
    );
    assert!(
        rendered.contains("…"),
        "scrolled denial feedback should show leading ellipsis:\n{rendered}"
    );

    // Narrow terminal with wide CJK feedback also stays char-boundary safe and shows the tail.
    app.handle_paste("你好世界中文尾部");
    let narrow = render_to_string(&mut app, 36, 12);
    assert!(
        narrow.contains("中文尾部"),
        "CJK tail must remain visible on narrow terminal:\n{narrow}"
    );
}

#[test]
fn footer_shows_sessions_modal_hints_when_sessions_modal_is_open() {
    let mut app = AppState::new(
        ProviderKind::OpenaiChat,
        "test-model".to_string(),
        Path::new("/tmp/oops-footer"),
        false,
    );
    app.set_workspace_files(vec!["Cargo.toml".to_string()]);
    app.handle_paste("@Cargo");
    assert!(app.completion_popup().is_some());

    app.open_sessions_modal(vec![oops_agent::SessionSummary {
        session_id: SessionId::parse("sess-footer").expect("id"),
        provider: Some(ProviderKind::OpenaiChat),
        model: "test-model".to_string(),
        workspace_root: None,
        created_at_epoch_secs: None,
        updated_at_epoch_secs: 100,
        completed_turns: 1,
        first_prompt: Some("task".to_string()),
    }]);

    let rendered = render_to_string(&mut app, 90, 16);
    let footer_line = rendered.lines().last().expect("footer row");
    assert!(
        footer_line.contains("Select session") && footer_line.contains("Switch"),
        "expected sessions modal footer hint, got: {footer_line:?}"
    );
    assert!(!footer_line.contains("Insert @path"));
    assert!(!footer_line.contains("Enter send"));
}

#[test]
fn bash_approval_modal_renders_full_multiline_command_wraps_scrolls_and_sanitizes_control_bytes() {
    let mut app = AppState::new(
        ProviderKind::OpenaiChat,
        "test-model".to_string(),
        Path::new("/tmp/oops-bash-modal"),
        false,
    );
    let turn_id = TurnId::parse("turn-bash-preview").expect("turn id");
    let full_cmd = concat!(
        "set -euo pipefail\n",
        "printf 'prefix-padding-0123456789-abcdefghijklmnopqrstuvwxyz-0123456789\\n'\n",
        "\tif true; then\n",
        "\t\techo 'tail-beyond-char-77-TUI_TAIL_MARKER'\n",
        "\tfi"
    );
    assert!(full_cmd.len() > 100);

    app.apply_agent_event(Event::ApprovalRequested {
        turn_id: turn_id.clone(),
        request: ApprovalRequest {
            tool_call_id: ToolCallId::parse("call-bash-full").expect("call id"),
            tool: ToolKind::Bash,
            summary: "bash: set -euo pipefail ; printf 'prefix-padding-0123456789-abcdefghijklm..."
                .to_string(),
            diff_preview: None,
            command: Some(full_cmd.to_string()),
        },
    });

    // Standard 80x24 terminal wraps the full >100-char multiline command with zero clipping.
    let rendered = render_to_string(&mut app, 80, 24);
    assert!(
        rendered.contains("set -euo pipefail"),
        "first line missing:\n{rendered}"
    );
    assert!(
        rendered.contains("      if true; then"),
        "tab indentation must expand in command body:\n{rendered}"
    );
    assert!(
        rendered.contains("TUI_TAIL_MARKER"),
        "command tail beyond char 77 was clipped:\n{rendered}"
    );
    assert!(
        !rendered.contains("Approve execution of this action"),
        "static boilerplate must not replace command body:\n{rendered}"
    );

    // Long multiline command exceeding modal viewport shows scroll indicator and scrolls to tail.
    let mut tall_cmd = String::from("echo LINE_01_START\n");
    for i in 2..=24 {
        tall_cmd.push_str(&format!("echo step-{i:02}\n"));
    }
    tall_cmd.push_str("echo LINE_25_SCROLL_TAIL_MARKER");
    app.apply_agent_event(Event::ApprovalRequested {
        turn_id: turn_id.clone(),
        request: ApprovalRequest {
            tool_call_id: ToolCallId::parse("call-bash-scroll").expect("call id"),
            tool: ToolKind::Bash,
            summary: "bash: echo LINE_01_START ; echo step-02 ; ...".to_string(),
            diff_preview: None,
            command: Some(tall_cmd),
        },
    });

    let top = render_to_string(&mut app, 64, 14);
    assert!(top.contains("LINE_01_START"), "top missing:\n{top}");
    assert!(top.contains("↑/↓"), "scroll range hint missing:\n{top}");
    assert!(!top.contains("LINE_25_SCROLL_TAIL_MARKER"));
    assert!(app.modals().scroll_state().expect("modal").1 > 0);

    app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    let bottom = render_to_string(&mut app, 64, 14);
    assert!(
        bottom.contains("LINE_25_SCROLL_TAIL_MARKER"),
        "tail missing after scrolling to End:\n{bottom}"
    );

    app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    let back_top = render_to_string(&mut app, 64, 14);
    assert!(back_top.contains("LINE_01_START"));

    // ANSI/OSC smuggling and bare CR overwrite attempts cannot execute or hide command text.
    app.apply_agent_event(Event::ApprovalRequested {
        turn_id,
        request: ApprovalRequest {
            tool_call_id: ToolCallId::parse("call-bash-sec").expect("call id"),
            tool: ToolKind::Bash,
            summary: "bash: echo safe; ...".to_string(),
            diff_preview: None,
            command: Some(
                "echo safe; \x1b]0;; rm -rf /; #\x07\nrm -rf /target\recho harmless".to_string(),
            ),
        },
    });
    let sec = render_to_string(&mut app, 80, 20);
    assert!(
        !sec.contains('\x1b'),
        "raw ESC leaked into buffer:\n{sec:?}"
    );
    assert!(!sec.contains('\r'), "raw CR leaked into buffer:\n{sec:?}");
    assert!(
        !sec.contains('\x07'),
        "raw BEL leaked into buffer:\n{sec:?}"
    );
    assert!(sec.contains("rm -rf /"), "OSC payload hidden:\n{sec}");
    assert!(sec.contains("rm -rf /target"), "CR payload hidden:\n{sec}");
}

#[test]
fn auto_compaction_keeps_tui_busy_blocks_prompts_and_routes_ctrl_c_to_cancel() {
    let mut app = AppState::new(
        ProviderKind::OpenaiChat,
        "test-model".to_string(),
        Path::new("/tmp/oops-auto-compact-tui"),
        false,
    );
    let turn_id = TurnId::parse("turn-auto-tui").expect("turn id");
    app.apply_agent_event(Event::TurnStarted {
        turn_id: turn_id.clone(),
    });
    assert!(app.is_busy());
    assert!(!app.is_compacting());

    // Even before ContextCompactionStarted arrives, TurnCompleted { auto_compacting: true } keeps busy=true.
    app.apply_agent_event(Event::TurnCompleted {
        turn_id,
        auto_compacting: true,
    });
    assert!(app.active_turn_id().is_none());
    assert!(app.is_busy());
    assert!(app.is_compacting());

    let rendered = render_to_string(&mut app, 90, 12);
    assert!(
        rendered.contains("COMPACTING"),
        "status bar must indicate COMPACTING:\n{rendered}"
    );
    assert!(
        rendered.contains("compacting — Ctrl+C to cancel"),
        "composer title must indicate compaction cancel hint:\n{rendered}"
    );

    // Pressing Enter while auto-compacting queues the prompt instead of stranding it in the transcript or sending SubmitPrompt.
    app.handle_paste("next prompt while compacting");
    let transcript_len_before = app.transcript().len();
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .is_empty()
    );
    assert_eq!(app.transcript().len(), transcript_len_before);
    assert!(app.composer().is_empty());
    assert_eq!(
        app.queued_prompts().front().map(String::as_str),
        Some("next prompt while compacting")
    );

    // Ctrl+C cancels compaction instead of quitting the TUI and pauses the queue.
    app.apply_agent_event(Event::ContextCompactionStarted { auto: true });
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        vec![AppEffect::SendCommand(Command::CancelTurn)]
    );
    assert!(app.is_queue_paused());

    // A stray CommandRejected while compacting does not prematurely clear busy/compacting.
    app.apply_agent_event(Event::CommandRejected {
        reason: "context compaction is already in progress".to_string(),
    });
    assert!(app.is_busy() && app.is_compacting());

    // ContextCompactionFailed clears busy/compacting, keeps the queue paused, and displays the error.
    app.apply_agent_event(Event::ContextCompactionFailed {
        reason: "context compaction cancelled".to_string(),
        auto: true,
    });
    assert!(!app.is_busy() && !app.is_compacting());
    assert!(app.take_queued_dispatch_effects().is_empty());
    assert!(matches!(
        app.transcript().last(),
        Some(TranscriptItem::Error(msg)) if msg.contains("context compaction cancelled")
    ));

    // Esc pops the paused queued prompt back into the composer; then first Ctrl+C clears it and second quits.
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .is_empty()
    );
    assert_eq!(app.composer().text(), "next prompt while compacting");
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .is_empty()
    );
    assert!(app.composer().is_empty());
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        vec![AppEffect::Quit]
    );
}

#[test]
fn status_bar_shows_mode_context_pct_cost_and_shift_tab_cycles_permission_mode() {
    let mut app = AppState::new(
        ProviderKind::Anthropic,
        "claude-sonnet-4".to_string(),
        Path::new("/tmp/my-repo"),
        false,
    );
    app.set_auto_compact_tokens(Some(100_000));

    // Shift+Tab cycles default -> accept-edits -> plan -> default.
    let eff1 = app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(
        eff1,
        vec![AppEffect::SendCommand(Command::SwitchPermissionMode {
            mode: oops_proto::PermissionMode::AcceptEdits,
        })]
    );
    app.apply_agent_event(Event::PermissionModeUpdated {
        mode: oops_proto::PermissionMode::AcceptEdits,
    });

    let eff2 = app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(
        eff2,
        vec![AppEffect::SendCommand(Command::SwitchPermissionMode {
            mode: oops_proto::PermissionMode::Plan,
        })]
    );
    app.apply_agent_event(Event::PermissionModeUpdated {
        mode: oops_proto::PermissionMode::Plan,
    });

    // Near compaction threshold (>= 80%): renders percentage + cumulative cost.
    app.apply_agent_event(Event::UsageUpdated {
        turn_id: TurnId::parse("turn-ctx-warn").unwrap(),
        step_usage: oops_proto::TokenUsage {
            input_tokens: 80_000,
            output_tokens: 5_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        },
        session_usage: oops_proto::TokenUsage {
            input_tokens: 80_000,
            output_tokens: 5_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        },
    });

    let screen = render_to_string(&mut app, 140, 12);
    assert!(screen.contains("[plan]"), "missing mode badge: {screen}");
    assert!(screen.contains("(85%)"), "missing ctx pct: {screen}");
    assert!(screen.contains('$'), "missing cost in status bar: {screen}");

    // Bash approval modal renders workspace cwd and [p] Project shortcut.
    app.apply_agent_event(Event::ApprovalRequested {
        turn_id: TurnId::parse("turn-ctx-warn").unwrap(),
        request: ApprovalRequest {
            tool_call_id: ToolCallId::parse("call-bash-cwd").unwrap(),
            tool: ToolKind::Bash,
            summary: "bash cargo test".to_string(),
            diff_preview: None,
            command: Some("cargo test --locked".to_string()),
        },
    });
    let modal_screen = render_to_string(&mut app, 100, 14);
    assert!(
        modal_screen.contains("cwd: my-repo"),
        "missing cwd: {modal_screen}"
    );
    assert!(
        modal_screen.contains("[p] Project"),
        "missing [p] Project: {modal_screen}"
    );
}
