mod app;
mod editor;
mod history;
mod keymap;
mod markdown;
mod slash;
mod theme;
mod tool_format;
mod ui;
mod ui_overlays;
mod ui_transcript;

use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Write as _};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event as TermEvent, EventStream, KeyEventKind, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::{Stream, StreamExt};
use oops_agent::{LlmProvider, SessionConfig, SessionHandle, spawn_session};
use oops_proto::Command;
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use tokio::time::MissedTickBehavior;

use crate::interactive::SHUTDOWN_SEND_TIMEOUT;
use crate::tui::app::{App, UiAction, no_color_enabled};
use crate::tui::history::InputHistory;

const MAX_PENDING_COMMANDS: usize = 64;
const MAX_EVENT_BATCH: usize = 256;

static PANIC_HOOK_INSTALLED: Once = Once::new();
// panic hook 全局只装一次，靠该标记限制仅在 TUI 激活态 panic 时恢复终端。
static TUI_ACTIVE: AtomicBool = AtomicBool::new(false);
static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);

fn restore_terminal_state() {
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    if KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = execute!(stdout, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        stdout,
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        Show
    );
}

fn should_enable_keyboard_enhancement() -> bool {
    should_enable_keyboard_enhancement_from_env(
        std::env::var("TERM_PROGRAM").ok().as_deref(),
        std::env::var("TERM").ok().as_deref(),
        std::env::var_os("KITTY_WINDOW_ID").is_some(),
        std::env::var_os("TMUX").is_some(),
    )
}

fn should_enable_keyboard_enhancement_from_env(
    term_program: Option<&str>,
    term: Option<&str>,
    has_kitty_window: bool,
    in_tmux: bool,
) -> bool {
    if in_tmux {
        return false;
    }
    if has_kitty_window {
        return true;
    }
    if let Some(prog) = term_program
        && matches!(
            prog.to_ascii_lowercase().as_str(),
            "ghostty" | "wezterm" | "iterm.app" | "kitty" | "alacritty" | "warpterminal" | "rio"
        )
    {
        return true;
    }
    term.is_some_and(|t| {
        let lower = t.to_ascii_lowercase();
        lower.contains("kitty")
            || lower.contains("ghostty")
            || lower.contains("wezterm")
            || lower.contains("foot")
            || lower.contains("alacritty")
    })
}

fn install_panic_hook() {
    PANIC_HOOK_INSTALLED.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if TUI_ACTIVE.swap(false, Ordering::SeqCst) {
                restore_terminal_state();
            }
            prev(info);
        }));
    });
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        TUI_ACTIVE.store(true, Ordering::SeqCst);

        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        ) {
            TUI_ACTIVE.store(false, Ordering::SeqCst);
            let _ = disable_raw_mode();
            return Err(err);
        }

        // 按终端环境零阻塞启用 Kitty 键盘增强协议（避免同步查询 DA1 在非标准 PTY/tmux 下卡顿 2s 并吞键）。
        if should_enable_keyboard_enhancement()
            && execute!(
                stdout,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .is_ok()
        {
            KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
        }

        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(err) => {
                TUI_ACTIVE.store(false, Ordering::SeqCst);
                restore_terminal_state();
                Err(err)
            }
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        TUI_ACTIVE.store(false, Ordering::SeqCst);
        let _ = disable_raw_mode();
        if KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst) {
            let _ = execute!(self.terminal.backend_mut(), PopKeyboardEnhancementFlags);
        }
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen,
            Show
        );
    }
}

#[cfg(unix)]
async fn wait_termination_signal() {
    use tokio::signal::unix::{SignalKind, signal};

    let mut sigterm = signal(SignalKind::terminate()).ok();
    let mut sighup = signal(SignalKind::hangup()).ok();
    match (sigterm.as_mut(), sighup.as_mut()) {
        (Some(term), Some(hup)) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = hup.recv() => {}
            }
        }
        (Some(term), None) => {
            let _ = term.recv().await;
        }
        (None, Some(hup)) => {
            let _ = hup.recv().await;
        }
        (None, None) => std::future::pending::<()>().await,
    }
}

#[cfg(not(unix))]
async fn wait_termination_signal() {
    std::future::pending::<()>().await;
}

pub async fn run_tui(
    provider: Arc<dyn LlmProvider>,
    config: SessionConfig,
    model: String,
) -> Result<ExitCode, String> {
    let persist_history = config.timeline.has_journal();
    let workspace_display = config.workspace.path().display().to_string();
    let context_window = config.context_window;
    let mut app = App::new(
        model,
        workspace_display,
        config.permission_mode,
        config.timeline.messages(),
    );
    app.set_context_window(context_window);
    app.no_color = no_color_enabled();
    if persist_history
        && let Ok(history) = tokio::task::spawn_blocking(InputHistory::load_default).await
    {
        app.set_history(history);
    }
    let mut handle = spawn_session(provider, config);
    let mut pending_cmds = VecDeque::new();
    let mut guard = TerminalGuard::enter().map_err(|err| format!("failed to init TUI: {err}"))?;
    let term_events = EventStream::new();

    let result = run_tui_event_loop(
        &mut guard.terminal,
        &mut app,
        &mut handle,
        &mut pending_cmds,
        term_events,
        wait_termination_signal(),
    )
    .await;

    // 先恢复终端屏幕再排空后台进程组与落盘历史，且 --no-session 时禁止写入历史文件。
    drop(guard);
    let actor_closed = matches!(result, Ok(TuiExit::ActorClosed));
    shutdown_tui_session(handle, pending_cmds, actor_closed).await;
    if persist_history {
        let mut history = app.take_history();
        let _ = tokio::task::spawn_blocking(move || history.save_default()).await;
    }

    match result? {
        TuiExit::Clean => Ok(ExitCode::SUCCESS),
        TuiExit::ActorClosed => {
            let _ = writeln!(io::stderr(), "error: session actor terminated unexpectedly");
            Ok(ExitCode::FAILURE)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TuiExit {
    Clean,
    ActorClosed,
}

async fn shutdown_tui_session(
    handle: SessionHandle,
    mut pending_cmds: VecDeque<Command>,
    actor_closed: bool,
) {
    if actor_closed {
        handle.wait_quiescent(SHUTDOWN_SEND_TIMEOUT).await;
    } else {
        if !pending_cmds
            .iter()
            .any(|cmd| matches!(cmd, Command::Shutdown))
        {
            pending_cmds.push_back(Command::Shutdown);
        }
        handle
            .shutdown_with_pending(pending_cmds, SHUTDOWN_SEND_TIMEOUT)
            .await;
    }
}

#[cfg(test)]
async fn run_tui_loop<B, S, F>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    mut handle: SessionHandle,
    term_events: S,
    term_signal: F,
) -> Result<TuiExit, String>
where
    B: Backend,
    S: Stream<Item = io::Result<TermEvent>> + Unpin,
    F: Future<Output = ()>,
{
    let mut pending_cmds = VecDeque::new();
    let res = run_tui_event_loop(
        terminal,
        app,
        &mut handle,
        &mut pending_cmds,
        term_events,
        term_signal,
    )
    .await;
    let actor_closed = matches!(res, Ok(TuiExit::ActorClosed));
    shutdown_tui_session(handle, pending_cmds, actor_closed).await;
    res
}

async fn run_tui_event_loop<B, S, F>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    handle: &mut SessionHandle,
    pending_cmds: &mut VecDeque<Command>,
    mut term_events: S,
    term_signal: F,
) -> Result<TuiExit, String>
where
    B: Backend,
    S: Stream<Item = io::Result<TermEvent>> + Unpin,
    F: Future<Output = ()>,
{
    let mut tick = tokio::time::interval(Duration::from_millis(120));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut dirty = true;
    let mut clean_quit = false;
    let mut actor_closed = false;

    tokio::pin!(term_signal);

    loop {
        if dirty {
            terminal
                .draw(|frame| ui::render(frame, app))
                .map_err(|err| format!("draw error: {err}"))?;
            dirty = false;
        }

        let can_read_input = pending_cmds.len() < MAX_PENDING_COMMANDS;

        tokio::select! {
            _ = tick.tick() => {
                if app.on_tick(Instant::now()) {
                    dirty = true;
                }
            }
            permit = handle.commands.reserve(), if !pending_cmds.is_empty() => {
                match permit {
                    Ok(permit) => {
                        if let Some(cmd) = pending_cmds.pop_front() {
                            permit.send(cmd);
                        }
                    }
                    Err(_) => {
                        actor_closed = true;
                        break;
                    }
                }
            }
            maybe_ev = handle.events.recv() => {
                match maybe_ev {
                    Some(ev) => {
                        app.apply_event(ev);
                        for _ in 0..MAX_EVENT_BATCH {
                            match handle.events.try_recv() {
                                Ok(next_ev) => app.apply_event(next_ev),
                                Err(_) => break,
                            }
                        }
                        dirty = true;
                    }
                    None => {
                        actor_closed = true;
                        break;
                    }
                }
            }
            maybe_term = term_events.next(), if can_read_input => {
                match maybe_term {
                    Some(Ok(TermEvent::Key(key))) => {
                        if key.kind == KeyEventKind::Release {
                            continue;
                        }
                        let actions = app.handle_key(key);
                        dirty = true;
                        for action in actions {
                            match action {
                                UiAction::Send(cmd) => pending_cmds.push_back(cmd),
                                UiAction::Quit => clean_quit = true,
                            }
                        }
                        if clean_quit {
                            break;
                        }
                    }
                    Some(Ok(TermEvent::Mouse(mouse))) => {
                        if app.handle_mouse(mouse) {
                            dirty = true;
                        }
                    }
                    Some(Ok(TermEvent::Paste(text))) => {
                        app.handle_paste(&text);
                        dirty = true;
                    }
                    Some(Ok(TermEvent::Resize(_, _))) => {
                        dirty = true;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => return Err(format!("terminal input error: {err}")),
                    None => {
                        clean_quit = true;
                        break;
                    }
                }
            }
            _ = &mut term_signal => {
                clean_quit = true;
                break;
            }
        }
    }

    if actor_closed && !clean_quit {
        Ok(TuiExit::ActorClosed)
    } else {
        Ok(TuiExit::Clean)
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{
        KeyCode, KeyEvent, KeyEventState, KeyModifiers, MouseEvent, MouseEventKind,
    };
    use futures_util::stream;
    use oops_proto::{ApprovalDecision, ApprovalPreview, Event, PermissionMode, ToolCallId};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use tokio::sync::mpsc;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn handles_prompt_followup_steer_cancel_and_mode_cycle() {
        let mut app = App::new(
            "test-model".into(),
            "/repo".into(),
            PermissionMode::Default,
            &[],
        );

        for c in "hello".chars() {
            assert!(app.handle_key(key(KeyCode::Char(c))).is_empty());
        }
        let actions = app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            actions,
            vec![UiAction::Send(Command::Prompt {
                text: "hello".into()
            })]
        );
        assert!(app.busy);
        app.apply_event(Event::TurnStarted {
            turn_id: oops_proto::TurnId::from_seq(1),
        });

        // 忙碌态默认 Enter 发送 FollowUp 排队，不打断当前回合。
        for c in "next".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            vec![UiAction::Send(Command::FollowUp {
                text: "next".into()
            })]
        );
        assert_eq!(app.queued_follow_ups.len(), 1);

        // 忙碌态 Alt+Enter 立即发送 Steer。
        for c in "stop".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
            vec![UiAction::Send(Command::Steer {
                text: "stop".into()
            })]
        );

        assert_eq!(
            app.handle_key(key(KeyCode::Esc)),
            vec![UiAction::Send(Command::Cancel)]
        );
        assert!(app.cancel_requested);

        assert_eq!(
            app.handle_key(key(KeyCode::BackTab)),
            vec![UiAction::Send(Command::SetPermissionMode {
                mode: PermissionMode::AutoEdit
            })]
        );
    }

    #[test]
    fn renders_transcript_and_docked_approval_diff_card() {
        let mut app = App::new(
            "grok-4.7".into(),
            "/repo".into(),
            PermissionMode::Default,
            &[],
        );
        app.apply_event(Event::TextDelta {
            text: "Patching file".into(),
        });
        app.apply_event(Event::ApprovalRequired {
            tool_use_id: ToolCallId::parse("c1").unwrap(),
            tool_name: "edit".into(),
            preview: ApprovalPreview::Diff {
                path: "src/lib.rs".into(),
                unified_diff: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n"
                    .into(),
            },
        });

        let backend = TestBackend::new(90, 26);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui::render(f, &mut app)).unwrap();

        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("grok-4.7"));
        assert!(rendered.contains("Patching file"));
        assert!(rendered.contains("Approval · edit"));
        assert!(rendered.contains("src/lib.rs"));

        let now = app.current_approval().unwrap().received_at;
        // 防误触窗口内忽略授权键（含默认选中 AllowOnce 的 Enter）与小写 a。
        assert!(
            app.handle_key_at(key(KeyCode::Enter), now + Duration::from_millis(50))
                .is_empty()
        );
        assert!(
            app.handle_key_at(key(KeyCode::Char('a')), now + Duration::from_secs(1))
                .is_empty()
        );
        assert!(app.current_approval().unwrap().hint.is_some());
        assert!(
            app.handle_key_at(key(KeyCode::Char('y')), now + Duration::from_millis(50))
                .is_empty()
        );
        assert!(
            app.handle_key_at(
                KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT),
                now + Duration::from_millis(50),
            )
            .is_empty()
        );

        let actions = app.handle_key_at(
            KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT),
            now + app::APPROVAL_KEY_GUARD + Duration::from_millis(10),
        );
        assert_eq!(
            actions,
            vec![UiAction::Send(Command::ApproveTool {
                tool_use_id: ToolCallId::parse("c1").unwrap(),
                decision: ApprovalDecision::AllowSession,
            })]
        );
        assert!(app.current_approval().is_none());
    }

    #[test]
    fn approval_queue_is_fifo_and_only_accepts_press_for_decisions() {
        let mut app = App::new("m".into(), "/repo".into(), PermissionMode::Default, &[]);
        for id in ["c1", "c2"] {
            app.apply_event(Event::ApprovalRequired {
                tool_use_id: ToolCallId::parse(id).unwrap(),
                tool_name: "bash".into(),
                preview: ApprovalPreview::Command {
                    command: format!("echo {id}"),
                    workdir: None,
                },
            });
        }
        assert_eq!(app.pending_approvals.len(), 2);
        // Command 预览不支持会话级免批，按 Shift+A 不得误放行。
        let after_guard = app.current_approval().unwrap().received_at
            + app::APPROVAL_KEY_GUARD
            + Duration::from_millis(10);
        assert!(
            app.handle_key_at(
                KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT),
                after_guard
            )
            .is_empty()
        );
        assert_eq!(app.pending_approvals.len(), 2);

        let repeat_y = KeyEvent {
            code: KeyCode::Char('y'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Repeat,
            state: KeyEventState::NONE,
        };
        assert!(app.handle_key_at(repeat_y, after_guard).is_empty());
        assert_eq!(app.pending_approvals.len(), 2);

        assert_eq!(
            app.handle_key_at(key(KeyCode::Char('y')), after_guard),
            vec![UiAction::Send(Command::ApproveTool {
                tool_use_id: ToolCallId::parse("c1").unwrap(),
                decision: ApprovalDecision::AllowOnce,
            })]
        );
        assert_eq!(app.pending_approvals.len(), 1);
        assert_eq!(
            app.current_approval().unwrap().tool_use_id,
            ToolCallId::parse("c2").unwrap()
        );

        // 拒绝操作不受防误触窗口限制。
        let immediate = app.current_approval().unwrap().received_at;
        assert_eq!(
            app.handle_key_at(key(KeyCode::Esc), immediate),
            vec![UiAction::Send(Command::ApproveTool {
                tool_use_id: ToolCallId::parse("c2").unwrap(),
                decision: ApprovalDecision::Deny { reason: None },
            })]
        );
        assert!(app.pending_approvals.is_empty());
    }

    #[tokio::test]
    async fn ignores_key_release_events_and_handles_clean_quit() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let (_ev_tx, ev_rx) = mpsc::channel(8);
        let handle = SessionHandle::from_channels(cmd_tx, ev_rx);
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        let press_a = KeyEvent {
            code: KeyCode::Char('a'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        let release_a = KeyEvent {
            code: KeyCode::Char('a'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        };

        let events = stream::iter(vec![
            Ok(TermEvent::Key(press_a)),
            Ok(TermEvent::Key(release_a)),
        ]);

        let exit = run_tui_loop(
            &mut terminal,
            &mut app,
            handle,
            events,
            std::future::pending::<()>(),
        )
        .await
        .unwrap();
        assert_eq!(exit, TuiExit::Clean);
        assert_eq!(app.input(), "a");
        assert_eq!(cmd_rx.recv().await, Some(Command::Shutdown));
    }

    #[tokio::test]
    async fn mouse_wheel_scrolls_transcript_in_event_loop() {
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (_ev_tx, ev_rx) = mpsc::channel(8);
        let handle = SessionHandle::from_channels(cmd_tx, ev_rx);
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        let long_text = (0..60)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.apply_event(Event::TextDelta { text: long_text });
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();

        let scroll_up = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        let events = stream::iter(vec![Ok(TermEvent::Mouse(scroll_up))]);

        let exit = run_tui_loop(
            &mut terminal,
            &mut app,
            handle,
            events,
            std::future::pending::<()>(),
        )
        .await
        .unwrap();
        assert_eq!(exit, TuiExit::Clean);
        assert!(app.scroll_from_bottom > 0);
    }

    #[tokio::test]
    async fn unexpected_actor_close_returns_actor_closed_status() {
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let handle = SessionHandle::from_channels(cmd_tx, ev_rx);
        drop(ev_tx);

        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let events = stream::pending::<io::Result<TermEvent>>();

        let exit = run_tui_loop(
            &mut terminal,
            &mut app,
            handle,
            events,
            std::future::pending::<()>(),
        )
        .await
        .unwrap();
        assert_eq!(exit, TuiExit::ActorClosed);
    }

    #[tokio::test]
    async fn termination_signal_triggers_graceful_shutdown() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let (_ev_tx, ev_rx) = mpsc::channel(8);
        let handle = SessionHandle::from_channels(cmd_tx, ev_rx);

        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let events = stream::pending::<io::Result<TermEvent>>();

        let exit = run_tui_loop(&mut terminal, &mut app, handle, events, async {})
            .await
            .unwrap();
        assert_eq!(exit, TuiExit::Clean);
        assert_eq!(cmd_rx.recv().await, Some(Command::Shutdown));
    }

    #[tokio::test]
    async fn bounded_channels_do_not_deadlock_in_tui_loop() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(2);
        let (ev_tx, ev_rx) = mpsc::channel(2);
        let handle = SessionHandle::from_channels(cmd_tx, ev_rx);

        let actor = tokio::spawn(async move {
            for i in 0..16 {
                ev_tx
                    .send(Event::TextDelta {
                        text: format!("chunk-{i} "),
                    })
                    .await
                    .unwrap();
            }
            let mut count = 0usize;
            while let Some(cmd) = cmd_rx.recv().await {
                if matches!(cmd, Command::Shutdown) {
                    break;
                }
                count += 1;
            }
            count
        });

        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        let mut keys = Vec::new();
        for _ in 0..10 {
            keys.push(Ok(TermEvent::Key(key(KeyCode::BackTab))));
        }
        keys.push(Ok(TermEvent::Key(KeyEvent::new(
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
        ))));

        let exit = tokio::time::timeout(
            Duration::from_secs(5),
            run_tui_loop(
                &mut terminal,
                &mut app,
                handle,
                stream::iter(keys),
                std::future::pending::<()>(),
            ),
        )
        .await
        .expect("tui loop should not deadlock")
        .unwrap();

        assert_eq!(exit, TuiExit::Clean);
        assert_eq!(actor.await.unwrap(), 10);
    }

    #[tokio::test]
    async fn bracketed_paste_inserts_multiline_text_without_submitting() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let (_ev_tx, ev_rx) = mpsc::channel(8);
        let handle = SessionHandle::from_channels(cmd_tx, ev_rx);

        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        let events = vec![Ok(TermEvent::Paste("line1\r\nline2".into()))];

        let exit = run_tui_loop(
            &mut terminal,
            &mut app,
            handle,
            stream::iter(events),
            std::future::pending::<()>(),
        )
        .await
        .unwrap();

        assert_eq!(exit, TuiExit::Clean);
        assert_eq!(app.input(), "line1\nline2");
        assert_eq!(cmd_rx.recv().await, Some(Command::Shutdown));
    }

    #[tokio::test]
    async fn event_loop_exits_before_awaiting_session_shutdown() {
        // 容量为 1 且预填满的命令通道：若 event_loop 内部阻塞等待 Shutdown 发送，则会在此处卡住。
        let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
        cmd_tx.try_send(Command::Tree).unwrap();
        let (_ev_tx, ev_rx) = mpsc::channel(8);
        let mut handle = SessionHandle::from_channels(cmd_tx, ev_rx);
        let mut pending_cmds = VecDeque::new();
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        let quit = stream::iter(vec![Ok(TermEvent::Key(KeyEvent::new(
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
        )))]);

        let exit = tokio::time::timeout(
            Duration::from_millis(200),
            run_tui_event_loop(
                &mut terminal,
                &mut app,
                &mut handle,
                &mut pending_cmds,
                quit,
                std::future::pending::<()>(),
            ),
        )
        .await
        .expect("event loop should return immediately so TerminalGuard can drop first")
        .unwrap();
        assert_eq!(exit, TuiExit::Clean);

        // 随后由 shutdown_tui_session 排空发送 Shutdown。
        let drain_task = tokio::spawn(async move {
            assert_eq!(cmd_rx.recv().await, Some(Command::Tree));
            assert_eq!(cmd_rx.recv().await, Some(Command::Shutdown));
        });
        shutdown_tui_session(handle, pending_cmds, false).await;
        drain_task.await.unwrap();
    }

    #[test]
    fn detects_kitty_keyboard_enhancement_safely_from_env() {
        assert!(should_enable_keyboard_enhancement_from_env(
            Some("ghostty"),
            Some("xterm-256color"),
            false,
            false
        ));
        assert!(should_enable_keyboard_enhancement_from_env(
            Some("iTerm.app"),
            Some("xterm-256color"),
            false,
            false
        ));
        assert!(should_enable_keyboard_enhancement_from_env(
            None,
            Some("xterm-kitty"),
            false,
            false
        ));
        assert!(should_enable_keyboard_enhancement_from_env(
            None,
            Some("xterm-256color"),
            true,
            false
        ));
        assert!(!should_enable_keyboard_enhancement_from_env(
            Some("Apple_Terminal"),
            Some("xterm-256color"),
            false,
            false
        ));
        // tmux 中默认不盲推 Kitty 协议，避免未开启 extended-keys 时产生异常序列。
        assert!(!should_enable_keyboard_enhancement_from_env(
            Some("ghostty"),
            Some("tmux-256color"),
            false,
            true
        ));
    }
}
