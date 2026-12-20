mod app;
mod ui;

#[cfg(test)]
mod tests;

use std::io::{self, Stdout};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event as CrosstermEvent, EventStream, KeyEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use oops_agent::{AgentRuntime, SessionConfig};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use app::{AppEffect, AppState};

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INSTALLED: Once = Once::new();

fn restore_terminal_best_effort() {
    let _ = disable_raw_mode();
    let mut out = io::stdout();
    let _ = execute!(out, DisableBracketedPaste, LeaveAlternateScreen);
}

fn install_panic_hook() {
    PANIC_HOOK_INSTALLED.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
                restore_terminal_best_effort();
            }
            prev(info);
        }));
    });
}

/// RAII guard ensuring raw mode, bracketed paste, and alternate screen are always restored.
struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen, EnableBracketedPaste) {
            let _ = disable_raw_mode();
            return Err(err.into());
        }
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(err) => {
                TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
                restore_terminal_best_effort();
                Err(err.into())
            }
        }
    }

    fn draw(&mut self, app: &mut AppState) -> Result<()> {
        self.terminal.draw(|frame| ui::render(frame, app))?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableBracketedPaste,
            LeaveAlternateScreen
        );
        let _ = self.terminal.show_cursor();
    }
}

/// Launches the interactive single-column streaming TUI bound to an `AgentRuntime` session.
pub async fn run(config: SessionConfig) -> Result<()> {
    let mut app = AppState::new(
        config.config.provider,
        config.config.model.clone(),
        &config.workspace_root,
        config.yolo,
    );

    let mut session = AgentRuntime::start_session(config).await?;
    let mut guard = TerminalGuard::enter()?;
    let mut input_events = EventStream::new();

    guard.draw(&mut app)?;

    loop {
        tokio::select! {
            maybe_agent_event = session.next_event() => {
                let Some(event) = maybe_agent_event else {
                    break;
                };
                app.apply_agent_event(event);
                // Coalesce bursts of queued streaming deltas into a single redraw.
                while let Some(queued) = session.try_next_event() {
                    app.apply_agent_event(queued);
                }
                guard.draw(&mut app)?;
            }
            maybe_term_event = input_events.next() => {
                let Some(term_res) = maybe_term_event else {
                    break;
                };
                match term_res? {
                    CrosstermEvent::Key(key)
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                    {
                        let effects = app.handle_key(key);
                        let mut should_quit = false;
                        for effect in effects {
                            match effect {
                                AppEffect::SendCommand(cmd) => {
                                    if session.send(cmd).await.is_err() {
                                        should_quit = true;
                                        break;
                                    }
                                }
                                AppEffect::Quit => {
                                    should_quit = true;
                                    break;
                                }
                            }
                        }
                        if should_quit {
                            break;
                        }
                        guard.draw(&mut app)?;
                    }
                    CrosstermEvent::Paste(text) => {
                        app.handle_paste(&text);
                        guard.draw(&mut app)?;
                    }
                    CrosstermEvent::Resize(_, _) => {
                        guard.draw(&mut app)?;
                    }
                    _ => {}
                }
            }
        }
    }

    drop(guard);
    session.shutdown().await?;
    Ok(())
}
