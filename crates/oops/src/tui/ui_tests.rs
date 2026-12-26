use std::ffi::OsStr;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{
    ApprovalPreview, BranchNode, EntryId, Event, PermissionMode, Role, SessionId, TodoItem,
    TodoStatus, ToolCallId, TurnId,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::Color;

use crate::interactive::sanitize_terminal_text;
use crate::tui::app::{App, ToolRunState, TranscriptItem, no_color_from_env_val};

use super::render;

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect()
}

fn assert_monochrome(terminal: &Terminal<TestBackend>) {
    for cell in terminal.backend().buffer().content() {
        assert_eq!(
            cell.fg,
            Color::Reset,
            "unexpected fg color on cell {cell:?}"
        );
        assert_eq!(
            cell.bg,
            Color::Reset,
            "unexpected bg color on cell {cell:?}"
        );
    }
}

#[test]
fn strips_ansi_csi_osc_and_control_chars() {
    let dirty = "\x1b[31;1mERR\x1b[0m\r\n\x1b]0;title\x07ok\x1b]8;;https://ex\x1b\\link\x1b]8;;\x1b\\\rbad\x07\t!";
    let clean = sanitize_terminal_text(dirty);
    assert_eq!(clean, "ERR\noklinkbad    !");
    assert!(!clean.contains('\x1b'));
    assert!(!clean.contains('\r'));
}

#[test]
fn renders_safely_on_tiny_terminals_across_overlays_without_panic() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    app.handle_paste("你好\n世界\n第三行\n第四行\n第五行");
    app.apply_event(Event::ApprovalRequired {
        tool_use_id: ToolCallId::parse("c1").unwrap(),
        tool_name: "bash".into(),
        preview: ApprovalPreview::Command {
            command: "\x1b[31mls\x1b[0m".into(),
            workdir: Some("/ws".into()),
        },
    });

    for (w, h) in [(0, 0), (1, 1), (2, 2), (4, 4), (10, 6)] {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
    }

    // 切到 Help 与 TreePicker 浮层也必须在极小终端下零 panic。
    app.pending_approvals.clear();
    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
    for (w, h) in [(0, 0), (4, 4), (20, 10)] {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
    }
}

#[test]
fn clamps_scroll_anchors_viewport_during_streaming_and_handles_huge_transcript() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    app.scroll_from_bottom = 9999;

    let mut terminal = Terminal::new(TestBackend::new(50, 14)).unwrap();
    terminal.draw(|f| render(f, &mut app)).unwrap();
    assert_eq!(app.scroll_from_bottom, 0);

    // 构造多行对话，向上滚动后流式新增内容必须锁住当前视口并显示 New output 徽标。
    let initial: String = (1..=30).map(|i| format!("row-{i}\n")).collect();
    app.apply_event(Event::TurnStarted {
        turn_id: TurnId::from_seq(1),
    });
    app.apply_event(Event::TextDelta { text: initial });
    terminal.draw(|f| render(f, &mut app)).unwrap();

    app.scroll_transcript_up(10);
    terminal.draw(|f| render(f, &mut app)).unwrap();
    let before_view = buffer_text(&terminal);
    assert!(before_view.contains("row-18"));

    app.apply_event(Event::TextDelta {
        text: "row-31\nrow-32\nrow-33\n".into(),
    });
    terminal.draw(|f| render(f, &mut app)).unwrap();
    let after_view = buffer_text(&terminal);
    assert!(after_view.contains("row-18"));
    assert!(after_view.contains("New output"));

    // 超过 u16::MAX 行时不得溢出 panic，且底部内容仍可见。
    let mut huge = "a\n".repeat(70_000);
    huge.push_str("BOTTOM_MARKER");
    app.transcript.push(TranscriptItem::Assistant {
        text: huge,
        thinking: String::new(),
    });
    app.scroll_to_bottom();
    terminal.draw(|f| render(f, &mut app)).unwrap();
    assert!(buffer_text(&terminal).contains("BOTTOM_MARKER"));

    app.scroll_from_bottom = 500;
    terminal.draw(|f| render(f, &mut app)).unwrap();
    assert_eq!(app.scroll_from_bottom, 500);
}

#[test]
fn renders_human_readable_tool_cards_and_collapsible_outputs_and_thinking() {
    let mut app = App::new(
        "claude-sonnet".into(),
        "/ws".into(),
        PermissionMode::Default,
        &[],
    );
    app.apply_event(Event::ThinkingDelta {
        text: "step 1\nstep 2".into(),
    });
    app.apply_event(Event::TextDelta {
        text: "Checking file.".into(),
    });
    app.apply_event(Event::ToolCallCompleted {
        id: ToolCallId::parse("c1").unwrap(),
        name: "read".into(),
        input_json: r#"{"path":"src/lib.rs","offset":1,"limit":20}"#.into(),
    });
    app.apply_event(Event::ToolExecutionCompleted {
        id: ToolCallId::parse("c1").unwrap(),
        name: "read".into(),
        output: "1| fn alpha() {}\n2| fn beta() {}\n3| fn gamma() {}".into(),
        is_error: false,
    });

    let mut terminal = Terminal::new(TestBackend::new(84, 22)).unwrap();
    terminal.draw(|f| render(f, &mut app)).unwrap();
    let collapsed = buffer_text(&terminal);
    // 默认折叠 Thinking 与成功工具正文，显示可读摘要而非原始 JSON。
    assert!(collapsed.contains("▸ Thinking (2 lines)"));
    assert!(!collapsed.contains("step 1"));
    assert!(collapsed.contains("Read src/lib.rs L1-20 · 3 lines"));
    assert!(!collapsed.contains("fn alpha()"));

    // 展开 Thinking 与工具输出后可见正文内容。
    app.show_thinking = true;
    app.expand_tools = true;
    terminal.draw(|f| render(f, &mut app)).unwrap();
    let expanded = buffer_text(&terminal);
    assert!(expanded.contains("▾ Thinking (2 lines)"));
    assert!(expanded.contains("step 1"));
    assert!(expanded.contains("fn alpha()"));
}

#[test]
fn rendered_transcript_contains_no_raw_ansi_escape() {
    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
    app.expand_tools = true;
    app.apply_event(Event::ToolExecutionCompleted {
        id: ToolCallId::parse("c1").unwrap(),
        name: "bash".into(),
        output: "\x1b[32mgreen ok\x1b[0m\roverwrite".into(),
        is_error: false,
    });

    let mut terminal = Terminal::new(TestBackend::new(60, 14)).unwrap();
    terminal.draw(|f| render(f, &mut app)).unwrap();

    let rendered = buffer_text(&terminal);
    assert!(rendered.contains("green okoverwrite"));
    assert!(!rendered.contains('\x1b'));
    assert!(!rendered.contains('\r'));
}

#[test]
fn todos_strip_renders_progress_adapts_to_tiny_screen_and_clears_on_branch_switch() {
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

    let mut terminal = Terminal::new(TestBackend::new(80, 22)).unwrap();
    terminal.draw(|f| render(f, &mut app)).unwrap();
    let rendered = buffer_text(&terminal);
    assert!(rendered.contains("Todos (1/3)"));
    assert!(rendered.contains("✓ Inspect code"));
    assert!(rendered.contains("▸ Ship feature"));
    assert!(rendered.contains("○ Run CI"));

    // 极小终端折叠任务条但在顶栏保留 todos 1/3 徽标。
    let mut tiny = Terminal::new(TestBackend::new(60, 8)).unwrap();
    tiny.draw(|f| render(f, &mut app)).unwrap();
    assert!(buffer_text(&tiny).contains("todos 1/3"));

    app.apply_event(Event::BranchSwitched {
        head: EntryId::from_seq(1),
        message_count: 1,
    });
    assert!(app.todos.is_empty());
}

#[test]
fn no_color_follows_spec_and_renders_monochrome_cells_across_all_views() {
    assert!(!no_color_from_env_val(None));
    assert!(!no_color_from_env_val(Some(OsStr::new(""))));
    assert!(no_color_from_env_val(Some(OsStr::new("1"))));
    assert!(no_color_from_env_val(Some(OsStr::new("false"))));

    let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Yolo, &[]);
    app.no_color = true;
    app.busy = true;
    app.show_thinking = true;
    app.expand_tools = true;
    app.usage.input_tokens = 12_000;
    app.queued_follow_ups.push_back("next prompt".into());
    app.transcript.push(TranscriptItem::User("hello".into()));
    app.transcript
        .push(TranscriptItem::Steer("focus tests".into()));
    app.transcript.push(TranscriptItem::Assistant {
        text: "# Title\n- item with `code` and **bold**".into(),
        thinking: "thought".into(),
    });
    app.transcript.push(TranscriptItem::Tool {
        id: ToolCallId::parse("c1").unwrap(),
        name: "edit".into(),
        input_json: r#"{"path":"a.rs"}"#.into(),
        output: Some("--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new".into()),
        state: ToolRunState::Done,
    });
    app.transcript.push(TranscriptItem::Notice {
        text: "warn".into(),
        is_error: false,
    });

    let mut terminal = Terminal::new(TestBackend::new(84, 26)).unwrap();

    // 1. 常规视图 + 斜杠命令面板
    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
    terminal.draw(|f| render(f, &mut app)).unwrap();
    assert_monochrome(&terminal);

    // 2. 审批卡片视图（选项模式与拒绝理由输入模式）
    app.apply_event(Event::ApprovalRequired {
        tool_use_id: ToolCallId::parse("c2").unwrap(),
        tool_name: "edit".into(),
        preview: ApprovalPreview::Diff {
            path: "a.rs".into(),
            unified_diff: "--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new".into(),
        },
    });
    terminal.draw(|f| render(f, &mut app)).unwrap();
    assert_monochrome(&terminal);

    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
    terminal.draw(|f| render(f, &mut app)).unwrap();
    assert_monochrome(&terminal);
    app.pending_approvals.clear();

    // 3. 分支选择器视图
    app.apply_event(Event::SessionTree {
        session_id: SessionId::parse("s1").unwrap(),
        head: Some(EntryId::from_seq(1)),
        nodes: vec![BranchNode {
            id: EntryId::from_seq(1),
            parent_id: None,
            role: Some(Role::User),
            preview: "first".into(),
            is_head: true,
            is_compaction: false,
        }],
    });
    terminal.draw(|f| render(f, &mut app)).unwrap();
    assert_monochrome(&terminal);

    // 4. 帮助浮层视图
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
    terminal.draw(|f| render(f, &mut app)).unwrap();
    assert_monochrome(&terminal);
}
