use std::collections::BTreeSet;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_agent::SessionSummary;
use oops_proto::{
    ApprovalDecision, ApprovalRequest, CheckpointSummary, Command, Event, PermissionMode,
    ProviderKind, SessionId, ToolCallId, ToolKind, TurnId,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Position;

use crate::tui::app::{AppEffect, AppState, TranscriptItem};
use crate::tui::modals::ModalKind;
use crate::tui::ui;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn new_app() -> AppState {
    AppState::new(
        ProviderKind::OpenaiResponses,
        "gpt-5".to_string(),
        Path::new("/tmp/oops-modals-test"),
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

fn sample_approval(call_id: &str, command: &str) -> ApprovalRequest {
    ApprovalRequest {
        tool_call_id: ToolCallId::parse(call_id).expect("tool call id"),
        tool: ToolKind::Bash,
        summary: format!("bash: {command}"),
        diff_preview: None,
        command: Some(command.to_string()),
    }
}

fn sample_checkpoints() -> Vec<CheckpointSummary> {
    vec![CheckpointSummary {
        turn_id: TurnId::parse("turn-cp-1").expect("turn id"),
        turn_index: 1,
        prompt_preview: "initial edit".to_string(),
        modified_files_after: vec!["src/lib.rs".to_string()],
        had_bash_after: false,
    }]
}

fn sample_sessions() -> Vec<SessionSummary> {
    vec![SessionSummary {
        session_id: SessionId::parse("sess-modal-1").expect("session id"),
        provider: Some(ProviderKind::OpenaiResponses),
        model: "gpt-5".to_string(),
        workspace_root: None,
        created_at_epoch_secs: None,
        updated_at_epoch_secs: 42,
        completed_turns: 2,
        first_prompt: Some("refactor modals".to_string()),
    }]
}

#[test]
fn blocking_approval_and_plan_modals_preempt_open_informational_modals() {
    let mut app = new_app();
    let turn_id = TurnId::parse("turn-preempt-1").expect("turn id");
    app.apply_agent_event(Event::TurnStarted {
        turn_id: turn_id.clone(),
    });

    // Open Help via `?`, then receive ApprovalRequested -> Approval immediately replaces Help.
    assert!(app.handle_key(key(KeyCode::Char('?'))).is_empty());
    assert_eq!(app.modals.active_kind(), Some(ModalKind::Help));

    let call_id = ToolCallId::parse("call-preempt-1").expect("call id");
    app.apply_agent_event(Event::ApprovalRequested {
        turn_id: turn_id.clone(),
        request: sample_approval(call_id.as_str(), "cargo test"),
    });
    assert_eq!(app.modals.active_kind(), Some(ModalKind::Approval));

    // Informational overlays must not clobber an active blocking approval overlay.
    app.modals.open_help();
    app.open_sessions_modal(sample_sessions());
    app.open_rewind_modal(sample_checkpoints());
    assert_eq!(app.modals.active_kind(), Some(ModalKind::Approval));

    // Subsequent keys route directly to the approval modal.
    let effects = app.handle_key(key(KeyCode::Char('a')));
    assert_eq!(
        effects,
        vec![AppEffect::SendCommand(Command::ResolveApproval {
            tool_call_id: call_id,
            decision: ApprovalDecision::AllowOnce,
            feedback: None,
        })]
    );
    assert!(!app.modals.is_open());

    // Now test Plan-mode completion preempting an open Copy modal.
    app.apply_agent_event(Event::PermissionModeUpdated {
        mode: PermissionMode::Plan,
    });
    let plan_turn = TurnId::parse("turn-preempt-plan").expect("turn id");
    app.apply_agent_event(Event::TurnStarted {
        turn_id: plan_turn.clone(),
    });
    app.apply_agent_event(Event::TextDelta {
        turn_id: plan_turn.clone(),
        delta: "## Plan\n```rust\nfn step_one() {}\n```".to_string(),
    });

    // Open Copy modal while turn is still streaming.
    app.modals.open_copy(vec![
        crate::tui::markdown::ExtractedCodeBlock {
            label: "Full reply".to_string(),
            content: "full".to_string(),
        },
        crate::tui::markdown::ExtractedCodeBlock {
            label: "rust (1L): fn step_one() {}".to_string(),
            content: "fn step_one() {}".to_string(),
        },
    ]);
    assert_eq!(app.modals.active_kind(), Some(ModalKind::Copy));

    // Completing the plan turn replaces Copy with PlanApproval.
    app.apply_agent_event(Event::TurnCompleted {
        turn_id: plan_turn,
        auto_compacting: false,
    });
    assert_eq!(app.modals.active_kind(), Some(ModalKind::PlanApproval));

    let approve_effects = app.handle_key(key(KeyCode::Char('a')));
    assert!(!app.modals.is_open());
    assert_eq!(approve_effects.len(), 2);
    assert_eq!(
        approve_effects[0],
        AppEffect::SendCommand(Command::SwitchPermissionMode {
            mode: PermissionMode::Default,
        })
    );
}

#[test]
fn mouse_wheel_scroll_is_captured_by_all_modals_and_never_leaks_to_transcript() {
    let mut app = new_app();
    for i in 1..=45 {
        app.transcript
            .push(TranscriptItem::Notice(format!("background line {i:02}")));
    }

    let mut term = Terminal::new(TestBackend::new(80, 16)).expect("term");
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("initial draw");
    assert!(app.max_scroll > 10, "background transcript must scroll");

    // Scroll transcript up to a mid-way anchor point.
    app.handle_mouse_scroll(true);
    app.handle_mouse_scroll(true);
    let anchored_offset = app.scroll_offset;
    assert!(!app.follow_tail);
    assert!(anchored_offset < app.max_scroll);

    // 1. Non-scrollable list modals (Copy, Sessions, Rewind) must capture wheel events.
    app.modals
        .open_copy(vec![crate::tui::markdown::ExtractedCodeBlock {
            label: "snippet".to_string(),
            content: "let x = 1;".to_string(),
        }]);
    app.handle_mouse_scroll(true);
    app.handle_mouse_scroll(false);
    assert_eq!(app.scroll_offset, anchored_offset);
    assert!(!app.follow_tail);

    app.open_sessions_modal(sample_sessions());
    app.handle_mouse_scroll(true);
    app.handle_mouse_scroll(false);
    assert_eq!(app.scroll_offset, anchored_offset);
    assert!(!app.follow_tail);

    app.open_rewind_modal(sample_checkpoints());
    app.handle_mouse_scroll(true);
    app.handle_mouse_scroll(false);
    assert_eq!(app.scroll_offset, anchored_offset);
    assert!(!app.follow_tail);

    // 2. Scrollable modals (Help, Approval, PlanApproval) scroll their own pane without moving transcript.
    app.modals.open_help();
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw help");
    assert!(app.modals.scroll_state().expect("help pane").1 > 0);
    app.handle_mouse_scroll(false);
    assert!(app.modals.scroll_state().expect("help pane").0 > 0);
    assert_eq!(app.scroll_offset, anchored_offset);
    app.handle_mouse_scroll(true);
    assert_eq!(app.modals.scroll_state().expect("help pane").0, 0);
    assert_eq!(app.scroll_offset, anchored_offset);

    let tall_cmd = (1..=30)
        .map(|i| format!("echo cmd-line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.modals
        .open_approval(sample_approval("call-scroll-wheel", &tall_cmd));
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw approval");
    assert!(app.modals.scroll_state().expect("approval pane").1 > 0);
    app.handle_mouse_scroll(false);
    assert!(app.modals.scroll_state().expect("approval pane").0 > 0);
    assert_eq!(app.scroll_offset, anchored_offset);

    let tall_plan = (1..=30)
        .map(|i| format!("- Plan step {i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.modals.open_plan(tall_plan);
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw plan");
    assert!(app.modals.scroll_state().expect("plan pane").1 > 0);
    app.handle_mouse_scroll(false);
    assert!(app.modals.scroll_state().expect("plan pane").0 > 0);
    assert_eq!(app.scroll_offset, anchored_offset);
}

#[test]
fn all_six_modals_hide_composer_cursor_and_show_distinct_footer_hints() {
    let mut app = new_app();
    let mut term = Terminal::new(TestBackend::new(110, 18)).expect("term");
    let mut seen_hints = BTreeSet::new();

    type OpenModalFn = fn(&mut AppState);
    let cases: [(&str, OpenModalFn); 6] = [
        ("help", |a| a.modals.open_help()),
        ("copy", |a| {
            a.modals
                .open_copy(vec![crate::tui::markdown::ExtractedCodeBlock {
                    label: "code".to_string(),
                    content: "fn main() {}".to_string(),
                }]);
        }),
        ("sessions", |a| a.open_sessions_modal(sample_sessions())),
        ("rewind", |a| a.open_rewind_modal(sample_checkpoints())),
        ("approval", |a| {
            a.modals
                .open_approval(sample_approval("call-cursor-1", "echo hi"));
        }),
        ("plan", |a| {
            a.modals.open_plan("## Plan\n1. Do work".to_string())
        }),
    ];

    for (name, open_modal) in cases {
        app.modals.clear();
        open_modal(&mut app);
        assert!(app.modals.is_open(), "{name} modal should be open");

        let hint = app
            .modals
            .footer_hint()
            .unwrap_or_else(|| panic!("{name} modal must provide a footer hint"));
        assert!(
            seen_hints.insert(hint),
            "footer hint for {name} must be distinct: {hint:?}"
        );

        term.set_cursor_position(Position::new(0, 0))
            .expect("reset cursor");
        term.draw(|frame| ui::render(frame, &mut app))
            .expect("draw modal");
        assert_eq!(
            term.get_cursor_position().expect("cursor"),
            Position::new(0, 0),
            "composer cursor must remain hidden while {name} modal is open"
        );
        let screen = buffer_to_string(term.backend().buffer());
        assert!(
            screen.contains(hint.trim()),
            "footer for {name} modal must render its hint {hint:?}:\n{screen}"
        );
    }

    // Closing the modal restores composer cursor placement.
    app.modals.clear();
    assert!(app.modals.footer_hint().is_none());
    term.set_cursor_position(Position::new(0, 0))
        .expect("reset cursor");
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw idle");
    assert_ne!(
        term.get_cursor_position().expect("cursor"),
        Position::new(0, 0),
        "idle composer must restore cursor position after modal closes"
    );
}
