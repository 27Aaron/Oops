mod app;
mod ui;

use std::io;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{Event as TermEvent, EventStream};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use oops_agent::{AnthropicClient, SessionConfig, spawn_session};
use oops_proto::Command;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::tui::app::{App, UiAction};

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

pub async fn run_tui(
    provider: Arc<AnthropicClient>,
    config: SessionConfig,
    model: String,
) -> Result<ExitCode, String> {
    let workspace_display = config.workspace.path().display().to_string();
    let mut app = App::new(
        model,
        workspace_display,
        config.permission_mode,
        &config.initial_history,
    );
    let mut handle = spawn_session(provider, config);
    let mut guard = TerminalGuard::enter().map_err(|err| format!("failed to init TUI: {err}"))?;
    let mut term_events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(120));

    loop {
        guard
            .terminal
            .draw(|frame| ui::render(frame, &app))
            .map_err(|err| format!("draw error: {err}"))?;

        tokio::select! {
            _ = tick.tick() => {
                app.on_tick();
            }
            maybe_ev = handle.events.recv() => {
                match maybe_ev {
                    Some(ev) => app.apply_event(ev),
                    None => break,
                }
            }
            maybe_term = term_events.next() => {
                match maybe_term {
                    Some(Ok(TermEvent::Key(key))) => {
                        let actions = app.handle_key(key);
                        let mut should_quit = false;
                        for action in actions {
                            match action {
                                UiAction::Send(cmd) => {
                                    let _ = handle.commands.send(cmd).await;
                                }
                                UiAction::Quit => should_quit = true,
                            }
                        }
                        if should_quit {
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => return Err(format!("terminal input error: {err}")),
                    None => break,
                }
            }
        }
    }

    let _ = handle.commands.send(Command::Shutdown).await;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use oops_proto::{ApprovalDecision, ApprovalPreview, Event, PermissionMode, ToolCallId};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn handles_prompt_steer_followup_cancel_and_mode_cycle() {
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

        for c in "stop".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            vec![UiAction::Send(Command::Steer {
                text: "stop".into()
            })]
        );

        for c in "next".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
            vec![UiAction::Send(Command::FollowUp {
                text: "next".into()
            })]
        );

        assert_eq!(
            app.handle_key(key(KeyCode::Esc)),
            vec![UiAction::Send(Command::Cancel)]
        );
        assert_eq!(
            app.handle_key(key(KeyCode::BackTab)),
            vec![UiAction::Send(Command::SetPermissionMode {
                mode: PermissionMode::AutoEdit
            })]
        );
    }

    #[test]
    fn renders_transcript_and_approval_diff_overlay() {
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
            tool_use_id: ToolCallId::new("c1"),
            tool_name: "edit".into(),
            preview: ApprovalPreview::Diff {
                path: "src/lib.rs".into(),
                unified_diff: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n"
                    .into(),
            },
        });

        let backend = TestBackend::new(90, 26);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui::render(f, &app)).unwrap();

        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("grok-4.7"));
        assert!(rendered.contains("Approval required: edit"));
        assert!(rendered.contains("File: src/lib.rs"));

        let actions = app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(
            actions,
            vec![UiAction::Send(Command::ApproveTool {
                tool_use_id: ToolCallId::new("c1"),
                decision: ApprovalDecision::AllowSession,
            })]
        );
        assert!(app.pending_approval.is_none());
    }
}
