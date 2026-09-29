use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{Command, Event, ProviderKind, TurnId};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use crate::tui::app::{AppEffect, AppState, MAX_QUEUED_PROMPTS};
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
fn busy_turn_prompt_queue_enqueues_fifo_enforces_cap_and_auto_dispatches_after_compaction() {
    let mut app = new_app();
    let turn1 = TurnId::parse("turn-q-1").unwrap();
    app.apply_agent_event(Event::TurnStarted {
        turn_id: turn1.clone(),
    });

    // Queue prompts up to cap in FIFO order.
    for idx in 1..=MAX_QUEUED_PROMPTS {
        app.handle_paste(&format!("queued prompt {idx}"));
        let effects = app.handle_key(key(KeyCode::Enter));
        assert!(effects.is_empty());
        assert!(app.composer().is_empty());
    }
    assert_eq!(app.queued_prompts().len(), MAX_QUEUED_PROMPTS);

    // Next enqueue beyond cap is rejected without losing the draft in the composer.
    app.handle_paste("overflow draft");
    assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
    assert_eq!(app.composer().text(), "overflow draft");
    assert_eq!(app.queued_prompts().len(), MAX_QUEUED_PROMPTS);
    assert!(
        app.footer_notice()
            .is_some_and(|n| n.contains("queue full"))
    );
    app.clear_composer();

    let rendered = render_to_string(&mut app, 90, 16);
    assert!(rendered.contains(&format!("[queued: {MAX_QUEUED_PROMPTS}]")));
    assert!(rendered.contains("queued prompt 1"));

    // TurnCompleted with auto_compacting=true must NOT dispatch queued prompts yet.
    app.apply_agent_event(Event::TurnCompleted {
        turn_id: turn1,
        auto_compacting: true,
    });
    assert!(app.is_busy() && app.is_compacting());
    assert!(app.take_queued_dispatch_effects().is_empty());

    // Once compaction finishes, FIFO item #1 dispatches automatically.
    app.apply_agent_event(Event::ContextCompacted {
        summary: "older context".to_string(),
    });
    let dispatched = app.take_queued_dispatch_effects();
    assert_eq!(
        dispatched,
        vec![AppEffect::SendCommand(Command::SubmitPrompt {
            prompt: "queued prompt 1".to_string(),
        })]
    );
    assert!(app.is_busy());
    assert_eq!(app.queued_prompts().len(), MAX_QUEUED_PROMPTS - 1);

    // Completing turn 2 cleanly dispatches FIFO item #2.
    let turn2 = TurnId::parse("turn-q-2").unwrap();
    app.apply_agent_event(Event::TurnStarted {
        turn_id: turn2.clone(),
    });
    app.apply_agent_event(Event::TurnCompleted {
        turn_id: turn2,
        auto_compacting: false,
    });
    let dispatched2 = app.take_queued_dispatch_effects();
    assert_eq!(
        dispatched2,
        vec![AppEffect::SendCommand(Command::SubmitPrompt {
            prompt: "queued prompt 2".to_string(),
        })]
    );
}

#[test]
fn failure_and_ctrl_c_pause_queue_and_esc_pops_tail_to_edit() {
    let mut app = new_app();
    let turn1 = TurnId::parse("turn-fail-1").unwrap();
    app.apply_agent_event(Event::TurnStarted {
        turn_id: turn1.clone(),
    });

    app.handle_paste("first waiting");
    let _ = app.handle_key(key(KeyCode::Enter));
    app.handle_paste("second waiting");
    let _ = app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.queued_prompts().len(), 2);

    // TurnFailed pauses the queue and preserves all queued items.
    app.apply_agent_event(Event::TurnFailed {
        turn_id: turn1,
        kind: oops_proto::TurnFailureKind::Provider,
        reason: "provider error".to_string(),
    });
    assert!(!app.is_busy());
    assert!(app.is_queue_paused());
    assert!(app.take_queued_dispatch_effects().is_empty());
    assert_eq!(app.queued_prompts().len(), 2);

    let rendered = render_to_string(&mut app, 90, 16);
    assert!(rendered.contains("[queued: 2 · paused]"));

    // Esc on empty composer pops the tail ("second waiting").
    assert!(app.handle_key(key(KeyCode::Esc)).is_empty());
    assert_eq!(app.composer().text(), "second waiting");
    assert_eq!(app.queued_prompts().len(), 1);

    // Esc on non-empty composer does NOT overwrite the active draft.
    assert!(app.handle_key(key(KeyCode::Esc)).is_empty());
    assert_eq!(app.composer().text(), "second waiting");
    assert_eq!(app.queued_prompts().len(), 1);

    // Clearing composer and pressing Esc pops the last remaining prompt and clears paused flag.
    app.clear_composer();
    assert!(app.handle_key(key(KeyCode::Esc)).is_empty());
    assert_eq!(app.composer().text(), "first waiting");
    assert!(app.queued_prompts().is_empty());
    assert!(!app.is_queue_paused());
}

#[test]
fn ctrl_s_manual_stash_is_independent_of_history_recall_and_preserves_badges() {
    let mut app = new_app();
    app.seed_prompt_history("previous command");

    // Draft with a large paste badge + surrounding text.
    app.handle_paste("check this: ");
    let big_log = (1..=14)
        .map(|i| format!("log line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.handle_paste(&big_log);
    assert!(app.composer().text().contains("[Pasted #1 · 14 lines]"));

    // Ctrl+S stashes the draft and displays `[stashed]` in the composer border.
    assert!(app.handle_key(ctrl('s')).is_empty());
    assert!(app.composer().is_empty());
    assert!(app.composer().has_manual_stash());
    let rendered = render_to_string(&mut app, 80, 16);
    assert!(rendered.contains("[stashed]"));

    // Up/Down history recall does NOT disturb manual_stash.
    let _ = app.handle_key(key(KeyCode::Up));
    assert_eq!(app.composer().text(), "previous command");
    assert!(app.composer().has_manual_stash());
    let _ = app.handle_key(key(KeyCode::Down));
    assert!(app.composer().is_empty());
    assert!(app.composer().has_manual_stash());

    // Ctrl+S on empty composer restores the stashed draft including its paste badge payload.
    assert!(app.handle_key(ctrl('s')).is_empty());
    assert!(!app.composer().has_manual_stash());
    assert!(app.composer().text().contains("[Pasted #1 · 14 lines]"));

    let effects = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![AppEffect::SendCommand(Command::SubmitPrompt {
            prompt: format!("check this: {big_log}"),
        })]
    );
}

#[test]
fn large_paste_badges_behave_atomically_on_cursor_motion_and_deletion_and_expand_losslessly() {
    let mut app = new_app();

    let block_one = (1..=12)
        .map(|i| format!("row-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.handle_paste("before ");
    app.handle_paste(&block_one);
    app.handle_paste(" after");

    assert_eq!(app.composer().text(), "before [Pasted #1 · 12 lines] after");

    // Move cursor to end of badge (" after" is 6 bytes).
    for _ in 0..6 {
        let _ = app.handle_key(key(KeyCode::Left));
    }
    let badge_end = "before [Pasted #1 · 12 lines]".len();
    assert_eq!(app.composer().cursor_byte(), badge_end);

    // One Left jumps across the entire badge atomically.
    let _ = app.handle_key(key(KeyCode::Left));
    assert_eq!(app.composer().cursor_byte(), "before ".len());

    // One Right jumps back to badge end atomically.
    let _ = app.handle_key(key(KeyCode::Right));
    assert_eq!(app.composer().cursor_byte(), badge_end);

    // One Backspace at badge end deletes the entire badge atomically.
    let _ = app.handle_key(key(KeyCode::Backspace));
    assert_eq!(app.composer().text(), "before  after");
    assert!(app.composer().active_paste_tokens().is_empty());

    // Oversized single-line paste (> 1 KiB) also collapses and deletes cleanly with Delete key.
    app.clear_composer();
    let long_single_line = "a".repeat(1200);
    app.handle_paste(&long_single_line);
    assert_eq!(app.composer().text(), "[Pasted #2 · 1200 bytes]");
    let _ = app.handle_key(key(KeyCode::Home));
    assert_eq!(app.composer().cursor_byte(), 0);
    let _ = app.handle_key(key(KeyCode::Delete));
    assert!(app.composer().is_empty());
    assert!(app.composer().active_paste_tokens().is_empty());

    // Single-pass expansion prevents recursive expansion when paste #1 mentions paste #2's token.
    let tricky_one = format!(
        "[Pasted #4 · 12 lines]\n{}",
        (2..=12)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let block_two = (1..=12)
        .map(|i| format!("second-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.handle_paste(&tricky_one);
    app.handle_paste("\n---\n");
    app.handle_paste(&block_two);
    let effects = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![AppEffect::SendCommand(Command::SubmitPrompt {
            prompt: format!("{tricky_one}\n---\n{block_two}"),
        })]
    );
}

#[test]
fn esc_cancels_active_busy_turn_when_no_modal_or_queued_prompt_pops() {
    let mut app = new_app();
    let turn_id = TurnId::parse("turn-esc-cancel").unwrap();
    app.apply_agent_event(Event::TurnStarted {
        turn_id: turn_id.clone(),
    });
    assert!(app.is_busy());

    // Pressing Esc while busy with no queued prompts dispatches CancelTurn immediately.
    let effects = app.handle_key(key(KeyCode::Esc));
    assert_eq!(effects, vec![AppEffect::SendCommand(Command::CancelTurn)]);

    // After TurnFailed returns to idle, user can immediately submit another prompt.
    app.apply_agent_event(Event::TurnFailed {
        turn_id,
        kind: oops_proto::TurnFailureKind::Cancelled,
        reason: "turn cancelled".to_string(),
    });
    assert!(!app.is_busy());
    app.handle_paste("next prompt");
    let next_effects = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        next_effects,
        vec![AppEffect::SendCommand(Command::SubmitPrompt {
            prompt: "next prompt".to_string(),
        })]
    );
}
