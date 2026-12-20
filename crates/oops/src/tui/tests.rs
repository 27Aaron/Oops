use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{
    ApprovalDecision, ApprovalRequest, Command, Event, HistoryItem, ProviderKind, SessionId,
    ToolCallId, ToolKind, TurnId,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use crate::tui::app::{AppEffect, AppState, ToolStatus, TranscriptItem};
use crate::tui::ui;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn sample_app() -> AppState {
    AppState::new(
        ProviderKind::OpenaiChat,
        "test-model".to_string(),
        Path::new("/tmp/oops-demo"),
        false,
    )
}

#[test]
fn composer_handles_utf8_multiline_input_submit_and_ctrl_c_semantics() {
    let mut app = sample_app();

    // Typing CJK + newline + ASCII + backspace
    for ch in ['你', '好'] {
        assert!(app.handle_key(key(KeyCode::Char(ch))).is_empty());
    }
    assert!(app.handle_key(ctrl('j')).is_empty());
    for ch in ['O', 'o', 'p', 'x'] {
        assert!(app.handle_key(key(KeyCode::Char(ch))).is_empty());
    }
    assert!(app.handle_key(key(KeyCode::Backspace)).is_empty());
    assert!(app.handle_key(key(KeyCode::Char('s'))).is_empty());
    assert_eq!(app.composer.text(), "你好\nOops");

    // Enter submits prompt and marks app busy
    let effects = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![AppEffect::SendCommand(Command::SubmitPrompt {
            prompt: "你好\nOops".to_string(),
        })]
    );
    assert!(app.busy);
    assert!(app.composer.text().is_empty());

    // Ctrl+C while busy cancels active turn without quitting
    assert_eq!(
        app.handle_key(ctrl('c')),
        vec![AppEffect::SendCommand(Command::CancelTurn)]
    );

    // Once idle after TurnFailed, Ctrl+C quits cleanly
    app.apply_agent_event(Event::TurnFailed {
        turn_id: TurnId::parse("t1").expect("id"),
        reason: "turn cancelled".to_string(),
    });
    assert!(!app.busy);
    assert_eq!(app.handle_key(ctrl('c')), vec![AppEffect::Quit]);
}

#[test]
fn streaming_tool_collapse_and_approval_modal_dispatch_work_end_to_end() {
    let mut app = sample_app();
    let turn_id = TurnId::parse("t1").expect("turn");
    let read_id = ToolCallId::parse("call-read").expect("call");
    let edit_id = ToolCallId::parse("call-edit").expect("call");

    app.apply_agent_event(Event::SessionStarted {
        session_id: SessionId::parse("sess-12345678").expect("sess"),
    });
    app.apply_agent_event(Event::TurnStarted {
        turn_id: turn_id.clone(),
    });
    app.apply_agent_event(Event::TextDelta {
        turn_id: turn_id.clone(),
        delta: "Checking ".to_string(),
    });
    app.apply_agent_event(Event::TextDelta {
        turn_id: turn_id.clone(),
        delta: "file...".to_string(),
    });

    app.apply_agent_event(Event::ToolCallStarted {
        turn_id: turn_id.clone(),
        tool_call_id: read_id.clone(),
        tool: ToolKind::Read,
        summary: "read Cargo.toml".to_string(),
    });
    app.apply_agent_event(Event::ToolCallCompleted {
        turn_id: turn_id.clone(),
        tool_call_id: read_id.clone(),
        tool: ToolKind::Read,
        ok: true,
        output: "1| [workspace]".to_string(),
    });

    // Normal read tool starts collapsed; Ctrl+T expands it, second Ctrl+T collapses it.
    assert!(matches!(
        app.transcript.last(),
        Some(TranscriptItem::Tool {
            status: ToolStatus::Succeeded,
            expanded: false,
            ..
        })
    ));
    app.handle_key(ctrl('t'));
    assert!(matches!(
        app.transcript.last(),
        Some(TranscriptItem::Tool { expanded: true, .. })
    ));
    app.handle_key(ctrl('t'));
    assert!(matches!(
        app.transcript.last(),
        Some(TranscriptItem::Tool {
            expanded: false,
            ..
        })
    ));

    // Approval modal opens with diff preview and dispatches AllowSession on 's'
    app.apply_agent_event(Event::ApprovalRequested {
        turn_id: turn_id.clone(),
        request: ApprovalRequest {
            tool_call_id: edit_id.clone(),
            tool: ToolKind::Edit,
            summary: "edit src/main.rs".to_string(),
            diff_preview: Some("--- a/src/main.rs\n+++ b/src/main.rs\n-old\n+new\n".to_string()),
        },
    });
    assert!(app.approval_modal.is_some());

    // CommandRejected while a turn is active must not clear busy state or dismiss the modal.
    app.apply_agent_event(Event::CommandRejected {
        reason: "another turn is already in progress".to_string(),
    });
    assert!(app.busy);
    assert!(app.approval_modal.is_some());

    let effects = app.handle_key(key(KeyCode::Char('s')));
    assert_eq!(
        effects,
        vec![AppEffect::SendCommand(Command::ResolveApproval {
            tool_call_id: edit_id,
            decision: ApprovalDecision::AllowSession,
        })]
    );
    assert!(app.approval_modal.is_none());

    app.apply_agent_event(Event::TurnCompleted { turn_id });
    assert!(!app.busy);
}

#[test]
fn renders_cleanly_on_standard_and_narrow_terminals_including_approval_modal() {
    let mut app = sample_app();
    let turn_id = TurnId::parse("t1").expect("turn");
    app.apply_agent_event(Event::SessionStarted {
        session_id: SessionId::parse("sess-abcdef12").expect("sess"),
    });
    app.apply_agent_event(Event::SessionHistory {
        items: vec![
            HistoryItem::User {
                content: "prior prompt".to_string(),
            },
            HistoryItem::Tool {
                tool_call_id: ToolCallId::parse("c-hist").expect("id"),
                tool: ToolKind::Read,
                summary: "read".to_string(),
                ok: true,
                output: "1| hi".to_string(),
            },
            HistoryItem::Assistant {
                content: "prior reply".to_string(),
            },
        ],
    });
    app.transcript
        .push(TranscriptItem::User("hello".to_string()));
    app.apply_agent_event(Event::TextDelta {
        turn_id: turn_id.clone(),
        delta: "Streaming reply".to_string(),
    });

    // Standard terminal render
    let mut standard = Terminal::new(TestBackend::new(100, 30)).expect("standard terminal");
    standard
        .draw(|frame| ui::render(frame, &mut app))
        .expect("draw standard");
    let rendered = buffer_to_string(standard.backend().buffer());
    assert!(rendered.contains("Oops"));
    assert!(rendered.contains("openai_chat:test-model"));
    assert!(rendered.contains("prior prompt"));
    assert!(rendered.contains("prior reply"));
    assert!(rendered.contains("Streaming reply"));

    // Approval modal render at narrow width must not panic and must show modal actions
    app.apply_agent_event(Event::ApprovalRequested {
        turn_id,
        request: ApprovalRequest {
            tool_call_id: ToolCallId::parse("c1").expect("id"),
            tool: ToolKind::Write,
            summary: "write hello.txt".to_string(),
            diff_preview: Some("--- a/hello.txt\n+++ b/hello.txt\n+hi\n".to_string()),
        },
    });
    let mut narrow = Terminal::new(TestBackend::new(28, 10)).expect("narrow terminal");
    narrow
        .draw(|frame| ui::render(frame, &mut app))
        .expect("draw narrow with modal");
    let narrow_text = buffer_to_string(narrow.backend().buffer());
    assert!(narrow_text.contains("Approval"));

    // Extremely tiny terminal fallback must never panic
    let mut tiny = Terminal::new(TestBackend::new(8, 4)).expect("tiny terminal");
    tiny.draw(|frame| ui::render(frame, &mut app))
        .expect("draw tiny");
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
