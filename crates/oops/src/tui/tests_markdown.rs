use std::path::Path;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{
    ApprovalRequest, Event, ProviderKind, ReasoningEffort, SessionId, TokenUsage, ToolCallId,
    ToolKind, TurnId,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::{Color, Modifier};

use crate::tui::app::{AppEffect, AppState, TranscriptItem};
use crate::tui::clipboard::{MAX_OSC52_BYTES, base64_encode, build_osc52_sequence};
use crate::tui::markdown::{extract_code_blocks, render_markdown_lines};
use crate::tui::ui;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn type_str(app: &mut AppState, text: &str) {
    for ch in text.chars() {
        let _ = app.handle_key(key(KeyCode::Char(ch)));
    }
}

fn new_app() -> AppState {
    AppState::new(
        ProviderKind::OpenaiResponses,
        "gpt-5.4".to_string(),
        Path::new("/tmp/workspace"),
        false,
    )
}

fn line_text(line: &ratatui::text::Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

#[test]
fn markdown_renders_headings_inline_styles_lists_quotes_hr_and_fences() {
    let md = "\
# Main Title
### Sub Heading
Plain **bold** and *italic* and `inline_code` text.
- bullet one
* bullet two
1. first item
2. second item
> quoted *note*
---
```rust
fn hello() -> &'static str { \"ok\" }
```";

    let lines = render_markdown_lines(md);

    // Heading 1 is bold Cyan
    assert_eq!(line_text(&lines[0]), "Main Title");
    assert_eq!(lines[0].spans[0].style.fg, Some(Color::Cyan));
    assert!(
        lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );

    // Heading 3 is bold Blue
    assert_eq!(line_text(&lines[1]), "Sub Heading");
    assert_eq!(lines[1].spans[0].style.fg, Some(Color::Blue));

    // Inline bold / italic / code spans
    assert_eq!(
        line_text(&lines[2]),
        "Plain bold and italic and inline_code text."
    );
    assert!(
        lines[2]
            .spans
            .iter()
            .any(|s| s.content == "bold" && s.style.add_modifier.contains(Modifier::BOLD))
    );
    assert!(
        lines[2]
            .spans
            .iter()
            .any(|s| s.content == "italic" && s.style.add_modifier.contains(Modifier::ITALIC))
    );
    assert!(
        lines[2]
            .spans
            .iter()
            .any(|s| s.content == "inline_code" && s.style.fg == Some(Color::Yellow))
    );

    // Lists
    assert!(line_text(&lines[3]).contains("• bullet one"));
    assert!(line_text(&lines[4]).contains("• bullet two"));
    assert!(line_text(&lines[5]).contains("1. first item"));
    assert!(line_text(&lines[6]).contains("2. second item"));

    // Blockquote
    assert!(line_text(&lines[7]).starts_with("│ quoted "));

    // Horizontal rule
    assert!(line_text(&lines[8]).contains("────"));

    // Fenced code block framed cleanly
    assert!(line_text(&lines[9]).contains("╭─ rust"));
    assert!(line_text(&lines[10]).contains("fn hello()"));
    assert!(line_text(&lines[11]).contains("╰────"));
}

#[test]
fn markdown_handles_unclosed_streaming_fence_cjk_and_strips_ansi() {
    let md = "中文 **加粗** \x1b[31mred\x1b[0m\n```python\nprint('streaming')";
    let lines = render_markdown_lines(md);
    assert_eq!(lines.len(), 3);
    assert_eq!(line_text(&lines[0]), "中文 加粗 red");
    assert!(!line_text(&lines[0]).contains('\x1b'));
    assert!(line_text(&lines[1]).contains("╭─ python"));
    assert!(line_text(&lines[2]).contains("print('streaming')"));
}

#[test]
fn markdown_extract_code_blocks_handles_multiple_fences() {
    let md = "\
Here is Rust:
```rust
let x = 1;
let y = 2;
```
And shell:
~~~bash
cargo test
~~~";
    let blocks = extract_code_blocks(md);
    assert_eq!(blocks.len(), 2);
    assert!(blocks[0].label.starts_with("rust (2L):"));
    assert_eq!(blocks[0].content, "let x = 1;\nlet y = 2;");
    assert!(blocks[1].label.starts_with("bash (1L):"));
    assert_eq!(blocks[1].content, "cargo test");
}

#[test]
fn status_and_cost_commands_report_config_and_cumulative_usage() {
    let mut app = new_app();
    app.apply_agent_event(Event::SessionStarted {
        session_id: SessionId::parse("sess-status-1").unwrap(),
    });
    app.apply_agent_event(Event::ConfigUpdated {
        provider: ProviderKind::Anthropic,
        model: "claude-sonnet-4".to_string(),
        reasoning_effort: Some(ReasoningEffort::High),
    });
    app.apply_agent_event(Event::UsageUpdated {
        turn_id: TurnId::parse("turn-1").unwrap(),
        step_usage: TokenUsage {
            input_tokens: 1_000,
            output_tokens: 200,
            cache_read_tokens: 800,
            cache_write_tokens: 100,
        },
        session_usage: TokenUsage {
            input_tokens: 4_000,
            output_tokens: 900,
            cache_read_tokens: 3_000,
            cache_write_tokens: 400,
        },
    });

    type_str(&mut app, "/status");
    let effects = app.handle_key(key(KeyCode::Enter));
    assert!(effects.is_empty());

    let Some(TranscriptItem::Notice(status_text)) = app.transcript().last().cloned() else {
        panic!("expected /status notice");
    };
    assert!(status_text.contains("anthropic:claude-sonnet-4"));
    assert!(status_text.contains("Reasoning Effort : high"));
    assert!(status_text.contains("sess-status-1"));
    assert!(status_text.contains("4000 in / 900 out"));
    assert!(status_text.contains("75% hit"));

    // Switch model mid-session and record usage on a second model, then check `/cost` breakdown.
    app.apply_agent_event(Event::ConfigUpdated {
        provider: ProviderKind::OpenaiResponses,
        model: "gpt-5-mini".to_string(),
        reasoning_effort: None,
    });
    app.apply_agent_event(Event::UsageUpdated {
        turn_id: TurnId::parse("turn-2").unwrap(),
        step_usage: TokenUsage {
            input_tokens: 2_000,
            output_tokens: 500,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        },
        session_usage: TokenUsage {
            input_tokens: 6_000,
            output_tokens: 1_400,
            cache_read_tokens: 3_000,
            cache_write_tokens: 400,
        },
    });

    type_str(&mut app, "/cost");
    let _ = app.handle_key(key(KeyCode::Enter));
    let Some(TranscriptItem::Notice(cost_text)) = app.transcript().last() else {
        panic!("expected /cost notice");
    };
    assert!(cost_text.contains("Session Cost Breakdown:"));
    assert!(cost_text.contains("anthropic:claude-sonnet-4"));
    assert!(cost_text.contains("openai_responses:gpt-5-mini"));
    assert!(cost_text.contains("Total"));
    assert!(cost_text.contains('$'));

    // `/model` supports `<provider>:<model> [effort]` and named profiles.
    let mut profiles = std::collections::BTreeMap::new();
    profiles.insert(
        "fast".to_string(),
        oops_proto::ResolvedModelProfile {
            provider: Some(ProviderKind::OpenaiResponses),
            model: "gpt-5-mini".to_string(),
            reasoning_effort: Some(ReasoningEffort::Low),
        },
    );
    app.set_model_profiles(profiles);

    type_str(&mut app, "/model fast");
    let fast_effects = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        fast_effects,
        vec![
            AppEffect::SendCommand(oops_proto::Command::SwitchProvider {
                provider: ProviderKind::OpenaiResponses,
                model: Some("gpt-5-mini".to_string()),
            }),
            AppEffect::SendCommand(oops_proto::Command::SwitchReasoningEffort {
                effort: Some(ReasoningEffort::Low),
            }),
        ]
    );

    type_str(&mut app, "/model anthropic:claude-sonnet-4 high");
    let cross_effects = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        cross_effects,
        vec![
            AppEffect::SendCommand(oops_proto::Command::SwitchProvider {
                provider: ProviderKind::Anthropic,
                model: Some("claude-sonnet-4".to_string()),
            }),
            AppEffect::SendCommand(oops_proto::Command::SwitchReasoningEffort {
                effort: Some(ReasoningEffort::High),
            }),
        ]
    );
}

#[test]
fn copy_command_direct_and_picker_modal_flows() {
    let mut app = new_app();

    // Empty transcript -> notice, no clipboard effect
    type_str(&mut app, "/copy");
    let effects = app.handle_key(key(KeyCode::Enter));
    assert!(effects.is_empty());
    assert!(matches!(
        app.transcript().last(),
        Some(TranscriptItem::Notice(msg)) if msg.contains("Nothing to copy")
    ));

    // Plain assistant reply without code blocks -> direct CopyToClipboard
    app.apply_agent_event(Event::TextDelta {
        turn_id: TurnId::parse("t-copy-1").unwrap(),
        delta: "Plain reply without fences.".to_string(),
    });
    type_str(&mut app, "/copy");
    let effects = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![AppEffect::CopyToClipboard {
            label: "latest assistant reply".to_string(),
            content: "Plain reply without fences.".to_string(),
        }]
    );
    assert!(!app.modals().is_open());

    // Assistant reply with fenced blocks -> opens CopyModal picker
    app.push_notice("next turn".to_string());
    app.apply_agent_event(Event::TextDelta {
        turn_id: TurnId::parse("t-copy-2").unwrap(),
        delta: "Summary:\n```rust\nfn main() {}\n```\n```sh\necho hi\n```".to_string(),
    });
    type_str(&mut app, "/copy");
    let effects = app.handle_key(key(KeyCode::Enter));
    assert!(effects.is_empty());
    assert_eq!(
        app.modals().active_kind(),
        Some(crate::tui::modals::ModalKind::Copy)
    );
    assert_eq!(app.modals().list_selection(), Some((0, 3))); // full reply + 2 code blocks

    // Render copy modal cleanly on a terminal backend
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| ui::render(f, &mut app)).unwrap();

    // Navigate down twice to pick the `sh` block and confirm
    let _ = app.handle_key(key(KeyCode::Down));
    let _ = app.handle_key(key(KeyCode::Down));
    let effects = app.handle_key(key(KeyCode::Enter));
    assert!(!app.modals().is_open());
    assert_eq!(
        effects,
        vec![AppEffect::CopyToClipboard {
            label: "sh (1L): echo hi".to_string(),
            content: "echo hi".to_string(),
        }]
    );
}

#[test]
fn osc52_base64_and_size_limit_contracts() {
    // RFC 4648 test vectors
    assert_eq!(base64_encode(b""), "");
    assert_eq!(base64_encode(b"f"), "Zg==");
    assert_eq!(base64_encode(b"fo"), "Zm8=");
    assert_eq!(base64_encode(b"foo"), "Zm9v");
    assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");

    let seq = build_osc52_sequence("hello").unwrap();
    assert_eq!(seq, "\x1b]52;c;aGVsbG8=\x07");

    assert!(build_osc52_sequence("").is_err());

    let oversized = "x".repeat(MAX_OSC52_BYTES + 1);
    let err = build_osc52_sequence(&oversized).unwrap_err();
    assert!(err.contains("exceeds OSC 52"));
}

#[test]
fn bell_triggers_on_approval_and_long_turns_only() {
    let mut app = new_app();
    let turn_id = TurnId::parse("turn-bell-1").unwrap();

    // Quick turn (< 5s) does NOT ring bell
    app.apply_agent_event(Event::TurnStarted {
        turn_id: turn_id.clone(),
    });
    app.apply_agent_event(Event::TurnCompleted {
        turn_id: turn_id.clone(),
        auto_compacting: false,
    });
    assert!(!app.take_pending_bell());

    // Long turn (>= 5s) DOES ring bell once
    let turn2 = TurnId::parse("turn-bell-2").unwrap();
    app.apply_agent_event(Event::TurnStarted {
        turn_id: turn2.clone(),
    });
    app.backdate_turn_start(Duration::from_secs(6));
    app.apply_agent_event(Event::TurnCompleted {
        turn_id: turn2,
        auto_compacting: false,
    });
    assert!(app.take_pending_bell());
    assert!(!app.take_pending_bell());

    // Approval request ALWAYS rings bell
    app.apply_agent_event(Event::ApprovalRequested {
        turn_id: TurnId::parse("turn-bell-3").unwrap(),
        request: ApprovalRequest {
            tool_call_id: ToolCallId::parse("call-1").unwrap(),
            tool: ToolKind::Bash,
            summary: "bash cargo test".to_string(),
            command: Some("cargo test".to_string()),
            diff_preview: None,
        },
    });
    assert!(app.take_pending_bell());
}

#[test]
fn markdown_renders_tables_and_syntax_highlighted_code_blocks() {
    let md = concat!(
        "| Tool | Status |\n",
        "| --- | --- |\n",
        "| `read` | ok |\n\n",
        "```rust\n",
        "pub fn add(a: u32) -> u32 { // sum\n",
        "    let msg = \"hi\";\n",
        "    42\n",
        "}\n",
        "```"
    );
    let lines = render_markdown_lines(md);
    let plain: Vec<String> = lines
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect();
    assert!(plain.iter().any(|l| l.contains("Tool") && l.contains("│")));
    assert!(plain.iter().any(|l| l.contains("─┼─")));
    assert!(plain.iter().any(|l| l.contains("read") && l.contains("ok")));

    // Fenced code line highlights keyword `pub`/`fn` in magenta and `// sum` comment in dark gray.
    let fn_line = lines
        .iter()
        .find(|l| l.spans.iter().any(|s| s.content == "pub"))
        .expect("highlighted rust line");
    assert!(
        fn_line
            .spans
            .iter()
            .any(|s| s.content == "pub" && s.style.fg == Some(Color::Magenta))
    );
    assert!(
        fn_line
            .spans
            .iter()
            .any(|s| s.content.contains("// sum") && s.style.fg == Some(Color::DarkGray))
    );

    let str_line = lines
        .iter()
        .find(|l| l.spans.iter().any(|s| s.content == "\"hi\""))
        .expect("highlighted string line");
    assert!(
        str_line
            .spans
            .iter()
            .any(|s| s.content == "\"hi\"" && s.style.fg == Some(Color::Green))
    );
}

#[test]
fn tool_completion_records_elapsed_duration_and_mouse_scroll_toggles_follow_tail() {
    let mut app = new_app();
    let turn_id = TurnId::parse("turn-tool-dur").unwrap();
    let call_id = ToolCallId::parse("call-dur-1").unwrap();

    app.apply_agent_event(Event::ToolCallStarted {
        turn_id: turn_id.clone(),
        tool_call_id: call_id.clone(),
        tool: ToolKind::Read,
        summary: "read src/main.rs".to_string(),
    });
    app.apply_agent_event(Event::ToolCallCompleted {
        turn_id,
        tool_call_id: call_id,
        tool: ToolKind::Read,
        ok: true,
        output: "fn main() {}".to_string(),
    });

    let rendered = crate::tui::transcript::build_transcript_lines(app.transcript());
    let header_text: String = rendered
        .first()
        .expect("tool header")
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(header_text.contains("[ok] read src/main.rs"));
    assert!(header_text.contains("ms)"));

    let _ = app.sync_transcript_viewport(10, 30);
    app.handle_mouse_scroll(true);
    assert!(!app.is_following_tail());
    assert_eq!(app.scroll_offset(), 17);

    app.handle_mouse_scroll(false);
    assert!(app.is_following_tail());
    assert_eq!(app.scroll_offset(), 20);
}
