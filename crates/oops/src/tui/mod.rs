mod app;
mod ui;

#[cfg(test)]
mod tests;

use std::io::{self, Stdout};

use anyhow::Result;
use crossterm::event::{Event as CrosstermEvent, EventStream, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use oops_agent::{AgentRuntime, SessionConfig};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use app::{AppEffect, AppState};

/// RAII guard ensuring raw mode and alternate screen are always restored on exit or unwind.
struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(err.into());
        }
        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(err) => {
                let _ = disable_raw_mode();
                let mut out = io::stdout();
                let _ = execute!(out, LeaveAlternateScreen);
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
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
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
                guard.draw(&mut app)?;
            }
            maybe_term_event = input_events.next() => {
                let Some(term_res) = maybe_term_event else {
                    break;
                };
                match term_res? {
                    CrosstermEvent::Key(key) if key.kind == KeyEventKind::Press => {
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
