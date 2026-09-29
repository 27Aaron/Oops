use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{Command, Event, HistoryItem, ProviderKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use crate::tui::app::{AppEffect, AppState, ToolStatus, TranscriptItem};
use crate::tui::completion::CompletionKind;
use crate::tui::ui;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn new_app() -> AppState {
    AppState::new(
        ProviderKind::OpenaiResponses,
        "gpt-5.4".to_string(),
        Path::new("/tmp/workspace"),
        false,
    )
}

fn render_to_string(app: &mut AppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal.draw(|f| ui::render(f, app)).expect("draw");
    let buf = terminal.backend().buffer();
    let mut lines = Vec::with_capacity(height as usize);
    for y in 0..height {
        let mut line = String::new();
        for x in 0..width {
            line.push_str(buf[(x, y)].symbol());
        }
        lines.push(line);
    }
    lines.join("\n")
}

#[test]
fn bang_mode_enters_exits_renders_distinct_title_and_dispatches_run_local_shell() {
    let mut app = new_app();

    // Typing `!` mid-prompt stays in normal prompt mode.
    let _ = app.handle_key(key(KeyCode::Char('h')));
    let _ = app.handle_key(key(KeyCode::Char('!')));
    assert!(!app.composer().is_shell_mode());
    assert_eq!(app.composer().text(), "h!");
    app.clear_composer();

    // Typing `!` on empty composer enters Shell mode.
    assert!(app.handle_key(key(KeyCode::Char('!'))).is_empty());
    assert!(app.composer().is_shell_mode());
    assert!(app.composer().is_empty());
    let rendered = render_to_string(&mut app, 80, 16);
    assert!(rendered.contains("Shell (!command)"));

    // Backspace on empty shell mode exits back to Prompt mode.
    let _ = app.handle_key(key(KeyCode::Backspace));
    assert!(!app.composer().is_shell_mode());

    // Esc on empty shell mode exits back to Prompt mode.
    let _ = app.handle_key(key(KeyCode::Char('!')));
    assert!(app.composer().is_shell_mode());
    let _ = app.handle_key(key(KeyCode::Esc));
    assert!(!app.composer().is_shell_mode());

    // Ctrl+C while idle in shell mode exits shell mode instead of quitting.
    let _ = app.handle_key(key(KeyCode::Char('!')));
    app.handle_paste("rm -rf nope");
    assert!(app.handle_key(ctrl('c')).is_empty());
    assert!(!app.composer().is_shell_mode());
    assert!(app.composer().is_empty());

    // Submitting a command in shell mode dispatches Command::RunLocalShell and exits shell mode.
    let _ = app.handle_key(key(KeyCode::Char('!')));
    app.handle_paste("git status --short");
    let effects = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![AppEffect::SendCommand(Command::RunLocalShell {
            command: "git status --short".to_string(),
        })]
    );
    assert!(!app.composer().is_shell_mode());
    assert!(app.is_busy());
    assert_eq!(app.composer().shell_history(), &["git status --short"]);
}

#[test]
fn shell_history_completion_is_isolated_from_prompt_history_and_safe_on_enter() {
    let mut app = new_app();
    app.seed_prompt_history("explain auth flow");
    app.seed_shell_history("cargo check");
    app.seed_shell_history("cargo test --locked");

    // Enter `!` mode -> unified CompletionPopup opens with ShellHistory only.
    let _ = app.handle_key(key(KeyCode::Char('!')));
    let popup = app
        .completion_popup()
        .expect("shell history completion popup should open");
    assert_eq!(popup.kind, CompletionKind::ShellHistory);
    assert_eq!(popup.items.len(), 2);
    assert!(popup.items.iter().all(|i| !i.label.contains("explain")));
    assert_eq!(popup.items[0].insert_text, "cargo test --locked");

    // Tab inserts selected shell history command without blind execution.
    let effects = app.handle_key(key(KeyCode::Tab));
    assert!(effects.is_empty());
    assert!(app.completion_popup().is_none());
    assert_eq!(app.composer().text(), "cargo test --locked");
    assert!(app.composer().is_shell_mode());

    // Typing a shorter command prefix (`cargo`) and pressing Enter without navigating runs what was typed.
    app.clear_composer();
    app.handle_paste("cargo");
    assert!(app.completion_popup().is_some());
    let effects = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![AppEffect::SendCommand(Command::RunLocalShell {
            command: "cargo".to_string(),
        })]
    );
    app.apply_agent_event(Event::LocalShellCompleted {
        command: "cargo".to_string(),
        ok: true,
        output: "exit_code: 0".to_string(),
    });

    // Navigating with Down then Enter fills the selected command into composer (safe, no auto-run).
    let _ = app.handle_key(key(KeyCode::Char('!')));
    let _ = app.handle_key(key(KeyCode::Down));
    let effects = app.handle_key(key(KeyCode::Enter));
    assert!(effects.is_empty());
    assert_eq!(app.composer().text(), "cargo test --locked");

    // Normal prompt Up-arrow history does NOT contain shell commands.
    app.clear_composer();
    app.exit_shell_mode();
    let _ = app.handle_key(key(KeyCode::Up));
    assert_eq!(app.composer().text(), "explain auth flow");
}

#[test]
fn local_shell_transcript_sanitizes_control_bytes_streams_tail_toggles_and_replays() {
    let mut app = new_app();
    app.apply_agent_event(Event::LocalShellStarted {
        command: "echo \x1b]0;evil\x07safe\roverwrite".to_string(),
    });
    assert!(app.is_busy());

    let mut streamed = String::new();
    for i in 1..=12 {
        streamed.push_str(&format!("out-line-{i:02}\n"));
    }
    app.apply_agent_event(Event::LocalShellOutputDelta { delta: streamed });

    let running = render_to_string(&mut app, 90, 20);
    assert!(running.contains("[! shell]"));
    assert!(!running.contains('\x1b'));
    assert!(!running.contains('\x07'));
    assert!(!running.contains('\r'));
    assert!(running.contains("[4 earlier lines]"));
    assert!(running.contains("out-line-12"));

    app.apply_agent_event(Event::LocalShellCompleted {
        command: "echo safe".to_string(),
        ok: true,
        output: "exit_code: 0\n--- stdout ---\nfinal-marker\n".to_string(),
    });
    assert!(!app.is_busy());
    assert!(matches!(
        app.transcript().last(),
        Some(TranscriptItem::LocalShell {
            status: ToolStatus::Succeeded,
            expanded: false,
            ..
        })
    ));

    // Ctrl+T expands and shows output, then collapses again.
    let _ = app.handle_key(ctrl('t'));
    let expanded = render_to_string(&mut app, 90, 20);
    assert!(expanded.contains("final-marker"));
    let _ = app.handle_key(ctrl('t'));
    assert!(matches!(
        app.transcript().last(),
        Some(TranscriptItem::LocalShell {
            expanded: false,
            ..
        })
    ));

    // SessionHistory replay restores LocalShell items and seeds shell history.
    let mut resumed = new_app();
    resumed.apply_agent_event(Event::SessionHistory {
        items: vec![HistoryItem::LocalShell {
            command: "git log -1 --oneline".to_string(),
            ok: true,
            output: "exit_code: 0".to_string(),
        }],
    });
    assert_eq!(
        resumed.composer().shell_history(),
        &["git log -1 --oneline"]
    );
    assert!(matches!(
        resumed.transcript().last(),
        Some(TranscriptItem::LocalShell {
            status: ToolStatus::Succeeded,
            ..
        })
    ));
}
