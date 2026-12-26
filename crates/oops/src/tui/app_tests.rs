use oops_proto::{EntryId, TurnId};

use super::*;

fn type_and_enter(app: &mut App, text: &str) -> Vec<UiAction> {
    for c in text.chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
}

#[test]
fn ignores_unhandled_ctrl_and_alt_combos_instead_of_inserting_chars() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT));
    app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE));
    assert_eq!(app.input, "z");
}

#[test]
fn double_ctrl_c_and_quit_command_work_while_busy() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    app.apply_event(Event::TurnStarted {
        turn_id: TurnId::from_seq(1),
    });
    assert!(app.busy);

    let first = app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(first, vec![UiAction::Send(Command::Cancel)]);
    assert!(app.cancel_requested);

    let second = app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(
        second,
        vec![UiAction::Send(Command::Shutdown), UiAction::Quit]
    );

    let mut app2 = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    app2.apply_event(Event::TurnStarted {
        turn_id: TurnId::from_seq(2),
    });
    assert_eq!(
        type_and_enter(&mut app2, "/quit"),
        vec![UiAction::Send(Command::Shutdown), UiAction::Quit]
    );
    assert_eq!(
        type_and_enter(&mut app2, "/exit"),
        vec![UiAction::Send(Command::Shutdown), UiAction::Quit]
    );
}

#[test]
fn warning_event_keeps_busy_and_pending_approvals() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    app.apply_event(Event::TurnStarted {
        turn_id: TurnId::from_seq(1),
    });
    app.apply_event(Event::ApprovalRequired {
        tool_use_id: ToolCallId::parse("c1").unwrap(),
        tool_name: "bash".into(),
        preview: ApprovalPreview::Generic {
            summary: "cmd".into(),
        },
    });
    app.apply_event(Event::Warning {
        message: "auto compaction skipped".into(),
    });
    assert!(app.busy);
    assert_eq!(app.pending_approvals.len(), 1);
    assert!(matches!(
        app.transcript.last(),
        Some(TranscriptItem::Notice { text, is_error: false }) if text.contains("auto compaction skipped")
    ));
}

#[test]
fn bare_slash_commands_do_not_fall_through_to_llm() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    assert!(type_and_enter(&mut app, "/fork").is_empty());
    assert!(!app.busy);
    assert!(type_and_enter(&mut app, "/mode").is_empty());
    assert!(!app.busy);
    assert!(type_and_enter(&mut app, "/fork a b").is_empty());
    assert!(!app.busy);
    assert!(type_and_enter(&mut app, "/quit extra").is_empty());
    assert!(!app.busy);
}

#[test]
fn compact_sets_busy_and_clears_only_when_not_in_turn() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    let actions = type_and_enter(&mut app, "/compact");
    assert_eq!(actions, vec![UiAction::Send(Command::Compact)]);
    assert!(app.busy);
    assert!(app.compacting);

    app.apply_event(Event::Compacted {
        entry_id: None,
        summary: "ok".into(),
        kept_messages: 2,
    });
    assert!(!app.busy);
    assert!(!app.compacting);

    app.apply_event(Event::TurnStarted {
        turn_id: TurnId::from_seq(1),
    });
    app.apply_event(Event::Compacted {
        entry_id: None,
        summary: "auto".into(),
        kept_messages: 4,
    });
    assert!(app.busy);

    let mut app_cancel = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    assert_eq!(
        type_and_enter(&mut app_cancel, "/compact"),
        vec![UiAction::Send(Command::Compact)]
    );
    assert!(app_cancel.busy && app_cancel.compacting);
    app_cancel.apply_event(Event::Error {
        code: oops_proto::ErrorCode::Cancelled,
        message: "compaction cancelled".into(),
        retryable: false,
    });
    assert!(!app_cancel.busy && !app_cancel.compacting);
    assert!(matches!(
        app_cancel.transcript.last(),
        Some(TranscriptItem::Notice {
            is_error: false,
            ..
        })
    ));
}

#[test]
fn hydrate_history_preserves_tools_and_branch_switch_clears_stale_view() {
    let history = vec![
        Message::user_text("read lib.rs"),
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: "Checking file".into(),
                },
                ContentBlock::ToolUse {
                    id: ToolCallId::parse("call-1").unwrap(),
                    name: "read".into(),
                    input_json: r#"{"path":"src/lib.rs"}"#.into(),
                },
            ],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: ToolCallId::parse("call-1").unwrap(),
                content: "1| pub fn hi() {}".into(),
                is_error: false,
            }],
        },
    ];

    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &history);
    assert!(app.transcript.iter().any(|item| matches!(
        item,
        TranscriptItem::Tool { id, name, output: Some(out), is_error: false, .. }
        if *id == ToolCallId::parse("call-1").unwrap() && name == "read" && out.contains("pub fn hi")
    )));

    app.scroll_from_bottom = 12;
    app.apply_event(Event::BranchSwitched {
        head: EntryId::from_seq(5),
        message_count: 2,
    });
    assert_eq!(app.scroll_from_bottom, 0);
    assert_eq!(app.transcript.len(), 1);
    assert!(matches!(
        &app.transcript[0],
        TranscriptItem::Notice { text, is_error: false } if text.contains("e-5")
    ));

    app.apply_event(Event::TurnCompleted {
        turn_id: TurnId::from_seq(1),
        stop_reason: StopReason::MaxTurns,
        usage: TokenUsage::default(),
    });
    assert!(matches!(
        app.transcript.last(),
        Some(TranscriptItem::Notice { text, is_error: true }) if text.contains("max_turns")
    ));
}

#[test]
fn paste_normalizes_newlines_and_history_recalls_previous_prompts() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    app.handle_paste("\x1b[31mfirst\x1b[0m\r\n\x07\u{202E}line");
    assert_eq!(app.input, "first\nline");
    let actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        actions,
        vec![UiAction::Send(Command::Prompt {
            text: "first\nline".into()
        })]
    );

    app.input = "draft".into();
    app.cursor = app.input.len();
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.input, "first\nline");
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.input, "draft");
}

#[test]
fn busy_slash_commands_never_leak_to_steer_and_followup_turns_do_not_merge_bubbles() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    app.apply_event(Event::TurnStarted {
        turn_id: TurnId::from_seq(1),
    });
    app.apply_event(Event::TextDelta {
        text: "first turn reply".into(),
    });

    // 运行中输入 /mode 应立即切换模式，输入 /compact 或 /tree 应本地拦截而非作为 Steer 发给模型。
    assert_eq!(
        type_and_enter(&mut app, "/mode yolo"),
        vec![UiAction::Send(Command::SetPermissionMode {
            mode: PermissionMode::Yolo
        })]
    );
    assert_eq!(app.permission_mode, PermissionMode::Yolo);
    assert!(type_and_enter(&mut app, "/compact").is_empty());
    assert!(type_and_enter(&mut app, "/tree").is_empty());

    app.apply_event(Event::TurnCompleted {
        turn_id: TurnId::from_seq(1),
        stop_reason: StopReason::EndTurn,
        usage: TokenUsage::default(),
    });
    // FollowUp 触发的新回合不得直接拼接到上一轮 Assistant 气泡末尾。
    app.apply_event(Event::TurnStarted {
        turn_id: TurnId::from_seq(2),
    });
    app.apply_event(Event::TextDelta {
        text: "second turn reply".into(),
    });

    let assistant_texts: Vec<&str> = app
        .transcript
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::Assistant { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        assistant_texts,
        vec!["first turn reply", "second turn reply"]
    );
}

#[test]
fn multiline_draft_moves_cursor_across_lines_before_recalling_history() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    let _ = type_and_enter(&mut app, "older history");
    app.apply_event(Event::TurnCompleted {
        turn_id: TurnId::from_seq(1),
        stop_reason: StopReason::EndTurn,
        usage: TokenUsage::default(),
    });

    app.handle_paste("alpha\nbeta");
    assert_eq!(app.input, "alpha\nbeta");
    assert_eq!(app.cursor, "alpha\nbeta".len());

    // 光标位于第 2 行时按 Up 应移回第 1 行而非覆盖多行草稿。
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.input, "alpha\nbeta");
    assert!(app.cursor <= "alpha".len());
}

#[test]
fn todos_panel_renders_progress_respects_no_color_and_clears_on_branch_switch() {
    use oops_proto::{EntryId, TodoItem, TodoStatus};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;

    use crate::tui::ui::render;

    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    app.apply_event(Event::TodosUpdated {
        items: vec![
            TodoItem {
                id: "1".into(),
                content: "Inspect code".into(),
                status: TodoStatus::Completed,
            },
            TodoItem {
                id: "2".into(),
                content: "Ship feature".into(),
                status: TodoStatus::InProgress,
            },
            TodoItem {
                id: "3".into(),
                content: "Run CI".into(),
                status: TodoStatus::Pending,
            },
        ],
    });

    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    terminal.draw(|f| render(f, &mut app)).unwrap();
    let rendered: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(rendered.contains("todos:1/3"));
    assert!(rendered.contains("Todos (1/3)"));
    assert!(rendered.contains("[x] Inspect code"));
    assert!(rendered.contains("[>] Ship feature"));
    assert!(rendered.contains("[ ] Run CI"));

    // NO_COLOR 模式下不得输出任何前景色/背景色。
    app.no_color = true;
    terminal.draw(|f| render(f, &mut app)).unwrap();
    for cell in terminal.backend().buffer().content() {
        assert_eq!(cell.fg, Color::Reset);
        assert_eq!(cell.bg, Color::Reset);
    }

    // 极小终端下折叠清单面板但仍保留状态栏徽标。
    let mut tiny = Terminal::new(TestBackend::new(60, 8)).unwrap();
    tiny.draw(|f| render(f, &mut app)).unwrap();
    let tiny_rendered: String = tiny
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(tiny_rendered.contains("todos:1/3"));

    // 切换分支时清空清单。
    app.apply_event(Event::BranchSwitched {
        head: EntryId::from_seq(1),
        message_count: 1,
    });
    assert!(app.todos.is_empty());
}
