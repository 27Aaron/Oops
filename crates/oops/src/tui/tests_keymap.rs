use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{
    ApprovalDecision, ApprovalRequest, Command, Event, ProviderKind, ToolCallId, ToolKind, TurnId,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use crate::tui::app::{AppEffect, AppState};
use crate::tui::ui;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn alt(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::ALT)
}

fn sample_app() -> AppState {
    AppState::new(
        ProviderKind::OpenaiChat,
        "test-model".to_string(),
        Path::new("/tmp/oops-keymap"),
        false,
    )
}

fn buffer_to_string(buf: &ratatui::buffer::Buffer) -> String {
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn readline_word_and_line_editing_handles_paths_multiline_and_multibyte_utf8() {
    let mut app = sample_app();

    app.handle_paste("crates/oops/src/app.rs\n你好 世界🚀");
    // Cursor is at end of line 2. Ctrl+A moves to line 2 start, not doc start.
    app.handle_key(ctrl('a'));
    assert_eq!(
        app.composer().cursor_byte(),
        "crates/oops/src/app.rs\n".len()
    );

    // Ctrl+Home jumps to document start; Ctrl+End jumps to document end.
    app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL));
    assert_eq!(app.composer().cursor_byte(), 0);
    app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
    assert_eq!(app.composer().cursor_byte(), app.composer().text().len());

    // Ctrl+W deletes emoji punctuation, then CJK word, preserving UTF-8 boundaries.
    app.handle_key(ctrl('w'));
    assert_eq!(app.composer().text(), "crates/oops/src/app.rs\n你好 世界");
    app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
    assert_eq!(app.composer().text(), "crates/oops/src/app.rs\n你好 ");

    // Ctrl+U clears the remainder of line 2; a second Ctrl+U deletes the newline.
    app.handle_key(ctrl('u'));
    assert_eq!(app.composer().text(), "crates/oops/src/app.rs\n");
    app.handle_key(ctrl('u'));
    assert_eq!(app.composer().text(), "crates/oops/src/app.rs");

    // Word motion & forward deletion on path segments.
    app.handle_key(key(KeyCode::Home));
    assert_eq!(app.composer().cursor_byte(), 0);
    app.handle_key(alt('f'));
    assert_eq!(app.composer().cursor_byte(), "crates".len());
    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT));
    assert_eq!(app.composer().cursor_byte(), "crates/".len());
    app.handle_key(alt('d'));
    assert_eq!(app.composer().text(), "crates//src/app.rs");

    // Ctrl+K kills to end of line.
    app.handle_key(ctrl('k'));
    assert_eq!(app.composer().text(), "crates/");

    // Alt+B moves back across slash then word.
    app.handle_key(alt('b'));
    assert_eq!(app.composer().cursor_byte(), "crates".len());
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
    assert_eq!(app.composer().cursor_byte(), 0);
}

#[test]
fn trailing_backslash_enter_ctrl_d_ctrl_l_and_two_stage_ctrl_c_behave_safely() {
    let mut app = sample_app();

    // Trailing backslash + Enter inserts a newline rather than submitting.
    app.handle_paste("line one\\");
    assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
    assert_eq!(app.composer().text(), "line one\n");
    assert!(!app.is_busy());

    // Ctrl+L requests full terminal redraw without disturbing draft.
    assert_eq!(app.handle_key(ctrl('l')), vec![AppEffect::Redraw]);
    assert_eq!(app.composer().text(), "line one\n");

    // Ctrl+D on non-empty draft performs forward delete instead of quitting.
    app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL));
    assert!(app.handle_key(ctrl('d')).is_empty());
    assert_eq!(app.composer().text(), "ine one\n");

    // First Ctrl+C while idle with non-empty draft clears input and shows footer hint.
    assert!(app.handle_key(ctrl('c')).is_empty());
    assert!(app.composer().is_empty());
    assert!(
        app.footer_notice()
            .is_some_and(|n| n.contains("Press Ctrl+C again to quit"))
    );

    let mut term = Terminal::new(TestBackend::new(80, 12)).expect("term");
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw footer notice");
    let rendered = buffer_to_string(term.backend().buffer());
    assert!(rendered.contains("Input cleared. Press Ctrl+C again to quit."));

    // Second Ctrl+C on empty idle composer exits.
    assert_eq!(app.handle_key(ctrl('c')), vec![AppEffect::Quit]);

    // Ctrl+D on empty idle composer exits; while busy it does not quit.
    assert_eq!(app.handle_key(ctrl('d')), vec![AppEffect::Quit]);
    app.apply_agent_event(Event::TurnStarted {
        turn_id: TurnId::parse("t-ctrl-d-busy").expect("turn"),
    });
    assert!(app.handle_key(ctrl('d')).is_empty());
}

#[test]
fn alt_home_end_and_proportional_page_scroll_track_viewport_height() {
    let mut app = sample_app();
    for i in 0..60 {
        app.push_notice(format!("entry {i}"));
    }

    let mut tall = Terminal::new(TestBackend::new(60, 26)).expect("tall term");
    tall.draw(|frame| ui::render(frame, &mut app))
        .expect("draw tall");
    assert!(app.transcript_viewport_height() >= 15);
    let tall_step = app.page_scroll_step_for_test();
    assert!(tall_step > 10);

    let bottom = app.scroll_offset();
    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(app.scroll_offset(), bottom - tall_step);
    assert!(!app.is_following_tail());

    app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::ALT));
    assert_eq!(app.scroll_offset(), 0);
    assert!(!app.is_following_tail());

    app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::ALT));
    assert_eq!(app.scroll_offset(), app.max_scroll());
    assert!(app.is_following_tail());
}

#[test]
fn approval_feedback_supports_cursor_motion_word_editing_and_windowed_render() {
    let mut app = sample_app();
    let call_id = ToolCallId::parse("call-edit-fb").expect("id");
    app.apply_agent_event(Event::ApprovalRequested {
        turn_id: TurnId::parse("t-fb").expect("turn"),
        request: ApprovalRequest {
            tool_call_id: call_id.clone(),
            tool: ToolKind::Bash,
            summary: "bash: rm -rf build".to_string(),
            diff_preview: None,
            command: Some("rm -rf build".to_string()),
        },
    });

    app.handle_key(key(KeyCode::Char('r')));
    app.handle_paste("run cargo check");
    // Move back one word (`check`), delete previous word (`cargo`), insert `fmt `.
    app.handle_key(alt('b'));
    app.handle_key(ctrl('w'));
    app.handle_paste("fmt ");
    assert_eq!(app.modals().active_feedback_text(), Some("run fmt check"));

    // Move to line start, verify mid-line rendering doesn't panic on narrow terminal.
    app.handle_key(ctrl('a'));
    app.handle_key(key(KeyCode::Right));
    let mut narrow = Terminal::new(TestBackend::new(34, 12)).expect("narrow");
    narrow
        .draw(|frame| ui::render(frame, &mut app))
        .expect("draw feedback modal");
    let screen = buffer_to_string(narrow.backend().buffer());
    assert!(screen.contains("Deny reason:"));

    let effects = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![AppEffect::SendCommand(Command::ResolveApproval {
            tool_call_id: call_id,
            decision: ApprovalDecision::Deny,
            feedback: Some("run fmt check".to_string()),
        })]
    );
}
