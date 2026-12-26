use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{ApprovalDecision, BranchNode, EntryId, TurnId};

use super::*;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn type_and_enter(app: &mut App, text: &str) -> Vec<UiAction> {
    for c in text.chars() {
        app.handle_key(key(KeyCode::Char(c)));
    }
    app.handle_key(key(KeyCode::Enter))
}

#[test]
fn ignores_unhandled_ctrl_and_alt_combos_instead_of_inserting_chars() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
    app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::ALT));
    app.handle_key(key(KeyCode::Char('q')));
    assert_eq!(app.input(), "q");
}

#[test]
fn safe_ctrl_c_clears_input_or_requires_confirm_and_ctrl_d_quits_when_idle() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    let t0 = Instant::now();

    for c in "draft prompt".chars() {
        app.handle_key_at(key(KeyCode::Char(c)), t0);
    }
    // 非空草稿时按 Ctrl+C 仅清空输入框，不误退会话。
    assert!(
        app.handle_key_at(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), t0)
            .is_empty()
    );
    assert!(app.input().is_empty());

    // 空输入框首次 Ctrl+C 仅提示再次确认，不立即退出。
    assert!(
        app.handle_key_at(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            t0 + Duration::from_millis(100),
        )
        .is_empty()
    );
    assert!(app.current_toast(t0 + Duration::from_millis(100)).is_some());

    // 确认窗口内第二次 Ctrl+C 优雅退出。
    assert_eq!(
        app.handle_key_at(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            t0 + Duration::from_millis(500),
        ),
        vec![UiAction::Send(Command::Shutdown), UiAction::Quit]
    );

    // 超过确认窗口后重新计时。
    let mut app2 = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    assert!(
        app2.handle_key_at(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), t0)
            .is_empty()
    );
    assert!(
        app2.handle_key_at(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            t0 + QUIT_CONFIRM_WINDOW + Duration::from_millis(50),
        )
        .is_empty()
    );

    // 空闲且输入框为空时 Ctrl+D 直接退出。
    assert_eq!(
        app2.handle_key_at(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL), t0),
        vec![UiAction::Send(Command::Shutdown), UiAction::Quit]
    );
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
fn unknown_and_malformed_slash_commands_never_fall_through_to_llm_but_paths_do() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    // 输入 `/fork` 回车先补全参数模板，再次空参数回车报错拦截而非发给模型。
    assert!(type_and_enter(&mut app, "/fork").is_empty());
    assert_eq!(app.input(), "/fork ");
    assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
    assert!(app.input().is_empty());
    assert!(!app.busy);

    // 输入 `/mode` 回车补全为 `/mode ` 并展开二级模式菜单，关闭菜单后回车报错拦截。
    assert!(type_and_enter(&mut app, "/mode").is_empty());
    assert_eq!(app.input(), "/mode ");
    app.handle_key(key(KeyCode::Esc));
    assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
    assert!(!app.busy);

    assert!(type_and_enter(&mut app, "/fork a b").is_empty());
    assert!(!app.busy);
    assert!(type_and_enter(&mut app, "/quit extra").is_empty());
    assert!(!app.busy);
    assert!(type_and_enter(&mut app, "/unknowncmd").is_empty());
    assert!(!app.busy);

    // 含二级斜杠的 Unix 绝对路径仍作为普通 Prompt 提交。
    assert_eq!(
        type_and_enter(&mut app, "/Users/aaron/main.rs"),
        vec![UiAction::Send(Command::Prompt {
            text: "/Users/aaron/main.rs".into()
        })]
    );
    assert!(app.busy);
}

#[test]
fn slash_palette_completes_executes_and_dismisses_cleanly() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    for c in "/mo".chars() {
        app.handle_key(key(KeyCode::Char(c)));
    }
    assert!(app.slash_palette.is_visible(app.input()));

    // Tab 补全带参数命令 `/mode ` 并展开二级模式选项。
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.input(), "/mode ");
    assert!(app.slash_palette.is_visible(app.input()));

    // 向下选择 auto-edit 并回车直接切换权限模式。
    app.handle_key(key(KeyCode::Down));
    let actions = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        actions,
        vec![UiAction::Send(Command::SetPermissionMode {
            mode: PermissionMode::AutoEdit
        })]
    );
    assert_eq!(app.permission_mode, PermissionMode::AutoEdit);

    // Esc 关闭命令面板但不清空输入。
    app.handle_key(key(KeyCode::Char('/')));
    assert!(app.slash_palette.is_visible(app.input()));
    app.handle_key(key(KeyCode::Esc));
    assert!(!app.slash_palette.is_visible(app.input()));
    assert_eq!(app.input(), "/");
}

#[test]
fn help_and_tree_picker_overlays_navigate_and_fork_branches() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    app.handle_key(key(KeyCode::F(1)));
    assert!(matches!(app.overlay, ActiveOverlay::Help));
    app.handle_key(key(KeyCode::Esc));
    assert!(matches!(app.overlay, ActiveOverlay::None));

    let e1 = EntryId::from_seq(1);
    let e2 = EntryId::from_seq(2);
    app.apply_event(Event::SessionTree {
        session_id: SessionId::parse("sess-1").unwrap(),
        head: Some(e2.clone()),
        nodes: vec![
            BranchNode {
                id: e1.clone(),
                parent_id: None,
                role: Some(Role::User),
                preview: "first step".into(),
                is_head: false,
                is_compaction: false,
            },
            BranchNode {
                id: e2.clone(),
                parent_id: Some(e1.clone()),
                role: Some(Role::Assistant),
                preview: "second step".into(),
                is_head: true,
                is_compaction: false,
            },
        ],
    });
    assert!(matches!(
        app.overlay,
        ActiveOverlay::TreePicker(ref picker) if picker.selected == 1
    ));

    // 上移选中 e-1 并按 Enter 触发分叉切换。
    app.handle_key(key(KeyCode::Up));
    let actions = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        actions,
        vec![UiAction::Send(Command::Fork { entry_id: e1 })]
    );
    assert!(matches!(app.overlay, ActiveOverlay::None));
}

#[test]
fn approval_card_supports_arrow_selection_and_deny_reason_feedback() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    app.apply_event(Event::ApprovalRequired {
        tool_use_id: ToolCallId::parse("c1").unwrap(),
        tool_name: "bash".into(),
        preview: ApprovalPreview::Command {
            command: "rm -rf build".into(),
            workdir: None,
        },
    });

    // bash 预览不应包含 AllowSession 选项。
    let actions_list = app.current_approval().unwrap().available_actions();
    assert!(!actions_list.contains(&ApprovalAction::AllowSession));
    assert_eq!(
        actions_list,
        vec![
            ApprovalAction::AllowOnce,
            ApprovalAction::Deny,
            ApprovalAction::DenyWithReason,
        ]
    );

    // 按 d 进入拒绝理由输入模式，输入文本并回车发送带理由的 Deny。
    app.handle_key(key(KeyCode::Char('d')));
    assert!(app.current_approval().unwrap().reason_mode);
    app.handle_paste("use cargo clean instead");
    let actions = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        actions,
        vec![UiAction::Send(Command::ApproveTool {
            tool_use_id: ToolCallId::parse("c1").unwrap(),
            decision: ApprovalDecision::Deny {
                reason: Some("use cargo clean instead".into()),
            },
        })]
    );
    assert!(app.current_approval().is_none());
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
        TranscriptItem::Tool { id, name, output: Some(out), state: ToolRunState::Done, .. }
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
    assert_eq!(app.input(), "first\nline");
    let actions = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        actions,
        vec![UiAction::Send(Command::Prompt {
            text: "first\nline".into()
        })]
    );

    app.editor.set_text("draft");
    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.input(), "first\nline");
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.input(), "draft");
}

#[test]
fn queued_followups_promote_into_user_messages_and_busy_slash_commands_stay_local() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    assert_eq!(
        type_and_enter(&mut app, "first prompt"),
        vec![UiAction::Send(Command::Prompt {
            text: "first prompt".into()
        })]
    );
    app.apply_event(Event::TurnStarted {
        turn_id: TurnId::from_seq(1),
    });
    app.apply_event(Event::TextDelta {
        text: "first turn reply".into(),
    });

    // 忙碌态按 Enter 排队 FollowUp，输入 /mode 立即切换，输入 /compact 或 /tree 本地拦截。
    assert_eq!(
        type_and_enter(&mut app, "queued follow-up"),
        vec![UiAction::Send(Command::FollowUp {
            text: "queued follow-up".into()
        })]
    );
    assert_eq!(app.queued_follow_ups.len(), 1);
    assert_eq!(
        type_and_enter(&mut app, "/mode yolo"),
        vec![UiAction::Send(Command::SetPermissionMode {
            mode: PermissionMode::Yolo
        })]
    );
    assert_eq!(app.permission_mode, PermissionMode::Yolo);
    assert!(type_and_enter(&mut app, "/compact").is_empty());
    assert!(type_and_enter(&mut app, "/tree").is_empty());

    // 忙碌态可通过 /steer 显式发送转向指令。
    assert_eq!(
        type_and_enter(&mut app, "/steer check errors"),
        vec![UiAction::Send(Command::Steer {
            text: "check errors".into()
        })]
    );

    app.apply_event(Event::TurnCompleted {
        turn_id: TurnId::from_seq(1),
        stop_reason: StopReason::EndTurn,
        usage: TokenUsage::default(),
    });
    // 队列中的 FollowUp 在下一回合 TurnStarted 时自动出队并插入为用户消息。
    app.apply_event(Event::TurnStarted {
        turn_id: TurnId::from_seq(2),
    });
    assert!(app.queued_follow_ups.is_empty());
    app.apply_event(Event::TextDelta {
        text: "second turn reply".into(),
    });

    let user_texts: Vec<&str> = app
        .transcript
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::User(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(user_texts, vec!["first prompt", "queued follow-up"]);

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
    assert_eq!(app.input(), "alpha\nbeta");
    assert_eq!(app.cursor(), "alpha\nbeta".len());

    // 光标位于第 2 行时按 Up 应移回第 1 行而非覆盖多行草稿。
    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.input(), "alpha\nbeta");
    assert!(app.cursor() <= "alpha".len());
}

#[test]
fn ctrl_t_and_ctrl_o_toggle_views_with_toast_instead_of_transcript_spam() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    assert!(!app.show_thinking);
    assert!(!app.expand_tools);

    app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
    assert!(app.show_thinking);
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(app.expand_tools);
    app.handle_key(key(KeyCode::BackTab));
    assert_eq!(app.permission_mode, PermissionMode::AutoEdit);

    // 本地开关与模式切换通过临时 Toast 提示，不污染对话记录。
    assert!(app.transcript.is_empty());
    assert!(app.current_toast(Instant::now()).is_some());
}
