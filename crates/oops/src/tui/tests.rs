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
            feedback: None,
        })]
    );
    assert!(app.approval_modal.is_none());

    // Deny with corrective feedback via `r` mode inside the approval modal.
    let fb_id = ToolCallId::parse("call-fb").expect("id");
    app.apply_agent_event(Event::ApprovalRequested {
        turn_id: turn_id.clone(),
        request: ApprovalRequest {
            tool_call_id: fb_id.clone(),
            tool: ToolKind::Bash,
            summary: "bash: rm -rf tmp".to_string(),
            diff_preview: None,
        },
    });
    assert!(app.handle_key(key(KeyCode::Char('r'))).is_empty());
    assert!(app.approval_modal.as_ref().expect("modal").feedback_mode);
    app.handle_paste("use cargo test\ninstead");
    // Esc backs out without submitting; re-entering `r` preserves typed feedback.
    assert!(app.handle_key(key(KeyCode::Esc)).is_empty());
    assert!(!app.approval_modal.as_ref().expect("modal").feedback_mode);
    assert!(app.handle_key(key(KeyCode::Char('r'))).is_empty());
    let fb_effects = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        fb_effects,
        vec![AppEffect::SendCommand(Command::ResolveApproval {
            tool_call_id: fb_id,
            decision: ApprovalDecision::Deny,
            feedback: Some("use cargo test instead".to_string()),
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

#[test]
fn wrapped_transcript_never_clips_bottom_and_strips_ansi_and_shows_truncation_notice() {
    let mut app = sample_app();
    let turn_id = TurnId::parse("t-wrap").expect("turn");

    // Deliberately include word-wrap heavy text where char-division undercounts visual rows.
    let mut long_reply = String::new();
    for i in 0..12 {
        long_reply.push_str(&format!(
            "item{i} extraordinarilylongunbrokenword_{i} trailing "
        ));
    }
    long_reply.push_str("FINAL_TAIL_MARKER");

    app.apply_agent_event(Event::TextDelta {
        turn_id: turn_id.clone(),
        delta: long_reply,
    });

    // Narrow 24x12 terminal must still follow tail all the way to FINAL_TAIL_MARKER.
    let mut term = Terminal::new(TestBackend::new(24, 12)).expect("narrow terminal");
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw wrapped transcript");
    let rendered = buffer_to_string(term.backend().buffer());
    assert!(
        rendered.contains("FINAL_TAIL_MARKER"),
        "bottom line was clipped:\n{rendered}"
    );

    // ANSI colors from bash output must be stripped and >40-line output must show omission notice.
    let call_id = ToolCallId::parse("c-ansi").expect("id");
    app.apply_agent_event(Event::ToolCallStarted {
        turn_id: turn_id.clone(),
        tool_call_id: call_id.clone(),
        tool: ToolKind::Bash,
        summary: "bash: cargo test".to_string(),
    });
    let mut many_lines = String::from("\x1b[32mpassed\x1b[0m\n");
    for i in 2..=45 {
        many_lines.push_str(&format!("line {i}\n"));
    }
    app.apply_agent_event(Event::ToolCallCompleted {
        turn_id,
        tool_call_id: call_id,
        tool: ToolKind::Bash,
        ok: false,
        output: many_lines,
    });

    let mut wide = Terminal::new(TestBackend::new(80, 50)).expect("wide terminal");
    wide.draw(|frame| ui::render(frame, &mut app))
        .expect("draw tool output");
    let wide_text = buffer_to_string(wide.backend().buffer());
    assert!(wide_text.contains("passed"));
    assert!(!wide_text.contains("[32m") && !wide_text.contains("[0m"));
    assert!(wide_text.contains("5 more lines omitted"));
}

#[test]
fn composer_handles_trailing_newline_scrolling_paste_modal_clamp_and_denied_summary() {
    let mut app = sample_app();

    // 1. Trailing newline advances cursor to row 1, col 0.
    app.handle_paste("hello\r\n");
    assert_eq!(app.composer.text(), "hello\n");
    let layout = ui::layout_composer(app.composer.text(), app.composer.cursor_byte(), 20);
    assert_eq!(layout.lines.len(), 2);
    assert_eq!((layout.cursor_row, layout.cursor_col), (1, 0));

    // 2. Multi-line paste (>4 lines) must not submit and must scroll to show the last line.
    app.handle_paste("line2\nline3\nline4\nline5\nLAST_COMPOSER_LINE");
    assert!(!app.busy);
    let mut term = Terminal::new(TestBackend::new(60, 20)).expect("terminal");
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw scrolled composer");
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("LAST_COMPOSER_LINE"),
        "composer did not scroll to cursor line:\n{screen}"
    );

    // 3. Approval modal scroll clamps to max_scroll and denied tool preserves original summary.
    let turn_id = TurnId::parse("t-modal").expect("turn");
    let edit_id = ToolCallId::parse("c-deny-summary").expect("id");
    app.apply_agent_event(Event::ApprovalRequested {
        turn_id: turn_id.clone(),
        request: ApprovalRequest {
            tool_call_id: edit_id.clone(),
            tool: ToolKind::Edit,
            summary: "edit src/important.rs".to_string(),
            diff_preview: Some(
                "--- a/src/important.rs\n+++ b/src/important.rs\n-a\n+b\n".to_string(),
            ),
        },
    });
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw modal");
    for _ in 0..10 {
        app.handle_key(key(KeyCode::PageDown));
    }
    let modal = app.approval_modal.as_ref().expect("modal open");
    assert_eq!(modal.scroll, modal.max_scroll);

    app.handle_key(key(KeyCode::Char('d')));
    app.apply_agent_event(Event::ToolCallCompleted {
        turn_id,
        tool_call_id: edit_id,
        tool: ToolKind::Edit,
        ok: false,
        output: "user denied edit src/important.rs".to_string(),
    });
    assert!(matches!(
        app.transcript.last(),
        Some(TranscriptItem::Tool { summary, .. }) if summary == "edit src/important.rs"
    ));

    // Retry status displays in the status bar and clears once assistant text resumes.
    let retry_turn = TurnId::parse("turn-retry").expect("turn");
    app.apply_agent_event(Event::TurnStarted {
        turn_id: retry_turn.clone(),
    });
    app.apply_agent_event(Event::RetryScheduled {
        turn_id: retry_turn.clone(),
        attempt: 1,
        max_attempts: 3,
        delay_ms: 2500,
        reason: "HTTP 429 Too Many Requests".to_string(),
    });
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw retry status");
    let retry_rendered = buffer_to_string(term.backend().buffer());
    assert!(retry_rendered.contains("RETRY 1/3 (2.5s)"));

    app.apply_agent_event(Event::TextDelta {
        turn_id: retry_turn,
        delta: "ok".to_string(),
    });
    assert_eq!(app.retry_status, None);
}

#[test]
fn running_bash_shows_rolling_eight_line_tail_and_auto_collapses_on_success() {
    let mut app = sample_app();
    let turn_id = TurnId::parse("turn-bash-stream").expect("turn");
    let call_id = ToolCallId::parse("call-bash-stream").expect("call");

    app.apply_agent_event(Event::ToolCallStarted {
        turn_id: turn_id.clone(),
        tool_call_id: call_id.clone(),
        tool: ToolKind::Bash,
        summary: "bash: cargo test".to_string(),
    });
    let mut live_lines = String::new();
    for i in 1..=12 {
        live_lines.push_str(&format!("\x1b[32mline-{i:02}\x1b[0m\n"));
    }
    app.apply_agent_event(Event::ToolOutputDelta {
        turn_id: turn_id.clone(),
        tool_call_id: call_id.clone(),
        delta: live_lines,
    });

    let mut term = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw running tail");
    let running_screen = buffer_to_string(term.backend().buffer());
    assert!(running_screen.contains("[4 earlier lines]"));
    assert!(running_screen.contains("line-05"));
    assert!(running_screen.contains("line-12"));
    assert!(!running_screen.contains("line-01"));
    assert!(!running_screen.contains("[32m"));

    // Completing with ok=true auto-collapses the bash block cleanly.
    app.apply_agent_event(Event::ToolCallCompleted {
        turn_id: turn_id.clone(),
        tool_call_id: call_id.clone(),
        tool: ToolKind::Bash,
        ok: true,
        output: "exit_code: 0\nline-12\n".to_string(),
    });
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw collapsed ok");
    let ok_screen = buffer_to_string(term.backend().buffer());
    assert!(ok_screen.contains("[ok] bash: cargo test"));
    assert!(!ok_screen.contains("line-12"));

    // A failing bash tool stays expanded automatically.
    let fail_id = ToolCallId::parse("call-bash-fail").expect("fail id");
    app.apply_agent_event(Event::ToolCallStarted {
        turn_id: turn_id.clone(),
        tool_call_id: fail_id.clone(),
        tool: ToolKind::Bash,
        summary: "bash: false".to_string(),
    });
    app.apply_agent_event(Event::ToolCallCompleted {
        turn_id,
        tool_call_id: fail_id,
        tool: ToolKind::Bash,
        ok: false,
        output: "exit_code: 1\nFAILED_BOOM\n".to_string(),
    });
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw expanded fail");
    let fail_screen = buffer_to_string(term.backend().buffer());
    assert!(fail_screen.contains("FAILED_BOOM"));

    // UsageUpdated renders compact context tokens and prompt-cache hit ratio in status bar.
    app.apply_agent_event(Event::UsageUpdated {
        turn_id: TurnId::parse("turn-usage").expect("turn"),
        step_usage: oops_proto::TokenUsage {
            input_tokens: 12_000,
            output_tokens: 400,
            cache_read_tokens: 9_600,
            cache_write_tokens: 0,
        },
        session_usage: oops_proto::TokenUsage {
            input_tokens: 24_000,
            output_tokens: 800,
            cache_read_tokens: 18_000,
            cache_write_tokens: 0,
        },
    });
    let mut wide_term = Terminal::new(TestBackend::new(100, 20)).expect("wide");
    wide_term
        .draw(|frame| ui::render(frame, &mut app))
        .expect("draw usage bar");
    let wide_screen = buffer_to_string(wide_term.backend().buffer());
    assert!(wide_screen.contains("ctx 12.4k"));
    assert!(wide_screen.contains("(80% hit)"));

    // ThinkingDelta renders collapsed by default and expands on Ctrl+T.
    let think_turn = TurnId::parse("turn-think").expect("turn");
    app.apply_agent_event(Event::ThinkingDelta {
        turn_id: think_turn,
        delta: "hidden reasoning detail".to_string(),
    });
    wide_term
        .draw(|frame| ui::render(frame, &mut app))
        .expect("draw collapsed thinking");
    let collapsed_think = buffer_to_string(wide_term.backend().buffer());
    assert!(collapsed_think.contains("[thinking]"));
    assert!(!collapsed_think.contains("hidden reasoning detail"));

    app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
    wide_term
        .draw(|frame| ui::render(frame, &mut app))
        .expect("draw expanded thinking");
    let expanded_think = buffer_to_string(wide_term.backend().buffer());
    assert!(expanded_think.contains("hidden reasoning detail"));
}

#[test]
fn slash_commands_dispatch_hot_switch_clear_help_and_sessions_modal() {
    let mut app = sample_app();

    // `/help` appends informational notice without entering busy mode.
    app.handle_paste("/help");
    assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
    assert!(!app.busy);
    assert!(matches!(
        app.transcript.last(),
        Some(TranscriptItem::Notice(msg)) if msg.contains("/sessions") && msg.contains("/clear")
    ));

    // `/model` and `/provider` emit protocol switch commands.
    app.handle_paste("/model claude-opus-4");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        vec![AppEffect::SendCommand(Command::SwitchModel {
            model: "claude-opus-4".to_string()
        })]
    );

    app.handle_paste("/provider anthropic claude-sonnet-4");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        vec![AppEffect::SendCommand(Command::SwitchProvider {
            provider: ProviderKind::Anthropic,
            model: Some("claude-sonnet-4".to_string()),
        })]
    );

    // ConfigUpdated updates status bar labels cleanly.
    app.apply_agent_event(Event::ConfigUpdated {
        provider: ProviderKind::Anthropic,
        model: "claude-sonnet-4".to_string(),
    });
    assert_eq!(app.provider_label, "anthropic");
    assert_eq!(app.model, "claude-sonnet-4");

    // `/clear` requests a fresh session.
    app.handle_paste("/clear");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        vec![AppEffect::ClearSession]
    );

    // `/sessions` requests opening the session picker modal; selecting emits SwitchSession.
    app.handle_paste("/sessions");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        vec![AppEffect::OpenSessionsPicker]
    );

    let s1 = SessionId::parse("sess-one").expect("s1");
    let s2 = SessionId::parse("sess-two").expect("s2");
    app.open_sessions_modal(vec![
        oops_agent::SessionSummary {
            session_id: s1,
            provider: Some(ProviderKind::OpenaiChat),
            model: "gpt-4o-mini".to_string(),
            workspace_root: None,
            created_at_epoch_secs: None,
            updated_at_epoch_secs: 100,
            completed_turns: 2,
            first_prompt: Some("first task".to_string()),
        },
        oops_agent::SessionSummary {
            session_id: s2.clone(),
            provider: Some(ProviderKind::Anthropic),
            model: "claude-sonnet-4".to_string(),
            workspace_root: None,
            created_at_epoch_secs: None,
            updated_at_epoch_secs: 90,
            completed_turns: 5,
            first_prompt: Some("second task".to_string()),
        },
    ]);
    assert!(app.sessions_modal.is_some());

    let mut term = Terminal::new(TestBackend::new(90, 20)).expect("term");
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw sessions modal");
    let modal_text = buffer_to_string(term.backend().buffer());
    assert!(modal_text.contains("Workspace Sessions"));
    assert!(modal_text.contains("second task"));

    app.handle_key(key(KeyCode::Down));
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        vec![AppEffect::SwitchSession(s2)]
    );
    assert!(app.sessions_modal.is_none());
}

#[test]
fn compact_slash_command_dispatches_and_renders_collapsible_divider_preserving_history() {
    let mut app = AppState::new(
        ProviderKind::OpenaiResponses,
        "gpt-5".to_string(),
        Path::new("/ws"),
        false,
    );

    // Earlier history plus a replayed compaction divider stay visible together.
    app.apply_agent_event(Event::SessionHistory {
        items: vec![
            HistoryItem::User {
                content: "earlier question".to_string(),
            },
            HistoryItem::Assistant {
                content: "earlier answer".to_string(),
            },
            HistoryItem::Compacted {
                summary: "Prior summary line".to_string(),
            },
        ],
    });

    // `/compact <focus>` dispatches Command::Compact with focus hint and marks busy.
    app.handle_paste("/compact keep API paths");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        vec![AppEffect::SendCommand(Command::Compact {
            focus: Some("keep API paths".to_string()),
        })]
    );
    assert!(app.busy);

    // Ctrl+C while compacting emits CancelTurn rather than Quit.
    assert_eq!(
        app.handle_key(ctrl('c')),
        vec![AppEffect::SendCommand(Command::CancelTurn)]
    );

    app.apply_agent_event(Event::ContextCompacted {
        summary: "Fresh compacted summary".to_string(),
    });
    assert!(!app.busy);

    let mut term = Terminal::new(TestBackend::new(90, 20)).expect("term");
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw collapsed divider");
    let collapsed = buffer_to_string(term.backend().buffer());
    assert!(collapsed.contains("earlier question"));
    assert!(collapsed.contains("[context compacted]"));
    assert!(!collapsed.contains("Fresh compacted summary"));

    // Ctrl+T expands compaction summaries for inspection.
    app.handle_key(ctrl('t'));
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw expanded divider");
    let expanded = buffer_to_string(term.backend().buffer());
    assert!(expanded.contains("Fresh compacted summary"));
}

#[test]
fn multiline_cursor_navigation_draft_preserving_history_and_alt_scrolling() {
    let mut app = sample_app();

    // Submit two prompts (one single-line, one multi-line) into composer history.
    app.handle_paste("first prompt");
    let _ = app.handle_key(key(KeyCode::Enter));
    app.apply_agent_event(Event::TurnCompleted {
        turn_id: TurnId::parse("t1").expect("t1"),
    });

    app.handle_paste("second row1\nsecond row2");
    let _ = app.handle_key(key(KeyCode::Enter));
    app.apply_agent_event(Event::TurnCompleted {
        turn_id: TurnId::parse("t2").expect("t2"),
    });

    // Type a 2-line unsent draft (including multi-byte UTF-8).
    app.handle_paste("你好世界\nabcd");
    assert_eq!(app.composer.text(), "你好世界\nabcd");
    assert_eq!(app.composer.cursor_byte(), "你好世界\nabcd".len());

    // First Up moves vertically within the draft to row 0 (char col 4 = end of "你好世界").
    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.composer.text(), "你好世界\nabcd");
    assert_eq!(app.composer.cursor_byte(), "你好世界".len());

    // Second Up (now on top row) recalls prompt #2 while stashing the unsent draft.
    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.composer.text(), "second row1\nsecond row2");

    // Third Up continues to prompt #1 cleanly.
    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.composer.text(), "first prompt");

    // Down moves back to prompt #2, then Down across its lines, then restores the stashed draft.
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.composer.text(), "second row1\nsecond row2");
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.composer.text(), "你好世界\nabcd");

    // Populate a tall transcript and verify Alt+Up / Alt+Down / PageUp / PageDown scroll it
    // without disturbing the composer draft.
    for i in 0..30 {
        app.transcript
            .push(TranscriptItem::Assistant(format!("transcript line {i}")));
    }
    let mut term = Terminal::new(TestBackend::new(60, 14)).expect("term");
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("initial draw");
    let bottom_scroll = app.scroll_offset;
    assert!(bottom_scroll > 5);

    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    assert_eq!(app.scroll_offset, bottom_scroll - 1);
    assert!(!app.follow_tail);

    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(app.scroll_offset, bottom_scroll.saturating_sub(11));

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
    assert_eq!(app.scroll_offset, bottom_scroll.saturating_sub(10));
    assert_eq!(app.composer.text(), "你好世界\nabcd");
}

#[test]
fn mention_popup_fuzzy_filters_inserts_normalized_path_and_dismisses_on_esc() {
    let mut app = sample_app();
    app.set_workspace_files(vec![
        "Cargo.toml".to_string(),
        "crates/agent/src/lib.rs".to_string(),
        "crates/oops/src/main.rs".to_string(),
    ]);

    // Email-like `@` inside an identifier must NOT trigger the file completion popup.
    app.handle_paste("email dev@example.com ");
    assert!(app.mention_popup.is_none());

    // Typing `@main` opens the popup with `crates/oops/src/main.rs` selected.
    app.handle_paste("@main");
    let popup = app.mention_popup.as_ref().expect("popup open");
    assert_eq!(popup.selected_path(), Some("crates/oops/src/main.rs"));

    // Renders floating popup cleanly above the composer.
    let mut term = Terminal::new(TestBackend::new(80, 20)).expect("term");
    term.draw(|frame| ui::render(frame, &mut app))
        .expect("draw mention popup");
    let screen = buffer_to_string(term.backend().buffer());
    assert!(screen.contains("@crates/oops/src/main.rs"));

    // Tab inserts normalized `@rel/path ` and closes popup without submitting.
    assert!(app.handle_key(key(KeyCode::Tab)).is_empty());
    assert!(app.mention_popup.is_none());
    assert_eq!(
        app.composer.text(),
        "email dev@example.com @crates/oops/src/main.rs "
    );

    // `@crates` shows multiple matches; Down selects second; Enter completes instead of submitting.
    app.handle_paste("@crates");
    let popup = app.mention_popup.as_ref().expect("popup open for crates");
    assert_eq!(popup.matches.len(), 2);
    let second = popup.matches[1].clone();
    assert!(app.handle_key(key(KeyCode::Down)).is_empty());
    assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
    assert!(!app.busy);
    assert!(app.mention_popup.is_none());
    assert!(app.composer.text().ends_with(&format!("@{second} ")));

    // Esc dismisses the popup while keeping the typed `@Cargo` token untouched.
    app.handle_paste("@Cargo");
    assert!(app.mention_popup.is_some());
    assert!(app.handle_key(key(KeyCode::Esc)).is_empty());
    assert!(app.mention_popup.is_none());
    assert!(app.composer.text().ends_with("@Cargo"));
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
