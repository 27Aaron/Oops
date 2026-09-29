mod app;
mod clipboard;
mod completion;
mod composer;
mod custom_commands;
mod editor;
mod history;
mod markdown;
mod modals;
mod runtime;
mod status;
mod transcript;
mod ui;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_completion;
#[cfg(test)]
mod tests_coverage;
#[cfg(test)]
mod tests_editor;
#[cfg(test)]
mod tests_keymap;
#[cfg(test)]
mod tests_lifecycle;
#[cfg(test)]
mod tests_local_shell;
#[cfg(test)]
mod tests_markdown;
#[cfg(test)]
mod tests_modals;
#[cfg(test)]
mod tests_queue;
#[cfg(test)]
mod tests_runtime;

use std::io::{self, Stdout, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    EventStream,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use oops_agent::{AgentRuntime, SessionConfig, default_sessions_dir, list_sessions};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use app::AppState;
use runtime::{InputDriver, RuntimeContext, TuiPaths};

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INSTALLED: Once = Once::new();

/// Narrow OS TTY port isolating raw terminal control from TUI orchestration.
trait TerminalPort {
    fn draw(&mut self, app: &mut AppState) -> Result<()>;
    fn clear(&mut self) -> Result<()>;
    fn write_escape(&mut self, bytes: &[u8]) -> Result<()>;
    fn suspend(&mut self) -> Result<()>;
    fn resume(&mut self) -> Result<()>;
}

fn write_terminal_restore(out: &mut impl io::Write) -> io::Result<()> {
    execute!(
        out,
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        Show
    )
}

fn restore_terminal_best_effort() {
    let _ = disable_raw_mode();
    let mut out = io::stdout();
    let _ = write_terminal_restore(&mut out);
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

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        ) {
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
}

impl TerminalPort for TerminalGuard {
    fn draw(&mut self, app: &mut AppState) -> Result<()> {
        self.terminal.draw(|frame| ui::render(frame, app))?;
        Ok(())
    }

    fn clear(&mut self) -> Result<()> {
        self.terminal.clear()?;
        Ok(())
    }

    fn write_escape(&mut self, bytes: &[u8]) -> Result<()> {
        self.terminal.backend_mut().write_all(bytes)?;
        self.terminal.backend_mut().flush()?;
        Ok(())
    }

    fn suspend(&mut self) -> Result<()> {
        TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
        disable_raw_mode()?;
        write_terminal_restore(self.terminal.backend_mut())?;
        self.terminal.backend_mut().flush()?;
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        enable_raw_mode()?;
        if let Err(err) = execute!(
            self.terminal.backend_mut(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        ) {
            let _ = disable_raw_mode();
            return Err(err.into());
        }
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        self.terminal.clear()?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen
        );
        let _ = self.terminal.show_cursor();
    }
}

#[cfg(test)]
struct TestTerminal {
    terminal: Terminal<ratatui::backend::TestBackend>,
    escapes: Vec<Vec<u8>>,
    draw_count: usize,
    clear_count: usize,
    suspend_count: usize,
    resume_count: usize,
    fail_draw_when: Option<(std::sync::Arc<AtomicBool>, String)>,
}

#[cfg(test)]
impl TestTerminal {
    fn new(width: u16, height: u16) -> Self {
        let backend = ratatui::backend::TestBackend::new(width, height);
        Self {
            terminal: Terminal::new(backend).expect("create test terminal"),
            escapes: Vec::new(),
            draw_count: 0,
            clear_count: 0,
            suspend_count: 0,
            resume_count: 0,
            fail_draw_when: None,
        }
    }

    fn fail_draw_when(
        mut self,
        armed: std::sync::Arc<AtomicBool>,
        message: impl Into<String>,
    ) -> Self {
        self.fail_draw_when = Some((armed, message.into()));
        self
    }

    fn escapes(&self) -> &[Vec<u8>] {
        &self.escapes
    }

    fn clear_count(&self) -> usize {
        self.clear_count
    }

    fn draw_count(&self) -> usize {
        self.draw_count
    }

    fn screen_text(&self) -> String {
        let buf = self.terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
impl TerminalPort for TestTerminal {
    fn draw(&mut self, app: &mut AppState) -> Result<()> {
        if let Some((ref armed, ref msg)) = self.fail_draw_when
            && armed.load(Ordering::SeqCst)
        {
            anyhow::bail!("{msg}");
        }
        self.terminal.draw(|frame| ui::render(frame, app))?;
        self.draw_count += 1;
        Ok(())
    }

    fn clear(&mut self) -> Result<()> {
        self.terminal.clear()?;
        self.clear_count += 1;
        Ok(())
    }

    fn write_escape(&mut self, bytes: &[u8]) -> Result<()> {
        self.escapes.push(bytes.to_vec());
        Ok(())
    }

    fn suspend(&mut self) -> Result<()> {
        self.suspend_count += 1;
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        self.resume_count += 1;
        self.terminal.clear()?;
        Ok(())
    }
}

pub(crate) async fn run(
    mut config: SessionConfig,
    initial_prompt: Option<String>,
    open_sessions_picker: bool,
) -> Result<()> {
    let paths = TuiPaths::default_system();
    let bootstrap = runtime::load_bootstrap(&config, &paths).await;
    let mut app = AppState::from_session_config(&config, bootstrap);

    if open_sessions_picker {
        match default_sessions_dir() {
            Ok(dir) => match list_sessions(&dir, Some(&config.workspace_root)).await {
                Ok(sessions) => app.open_sessions_modal(sessions),
                Err(err) => app.push_error(format!("Failed to list sessions: {err}")),
            },
            Err(err) => app.push_error(format!("Sessions directory unavailable: {err}")),
        }
    }

    let mut session = AgentRuntime::start_session(config.clone()).await?;
    let mut terminal = TerminalGuard::enter()?;
    let mut input = InputDriver::Live(Some(EventStream::new()));

    let mut ctx = RuntimeContext {
        session: &mut session,
        config: &mut config,
        app: &mut app,
        terminal: &mut terminal,
        input: &mut input,
        paths: &paths,
    };

    runtime::run_session_with_terminal(&mut ctx, initial_prompt).await
}
