use oops_proto::ApprovalPreview;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};

use crate::interactive::{compact_one_line, sanitize_terminal_text};
use crate::tui::app::{ApprovalAction, PendingApproval, TreePickerState};
use crate::tui::slash::PaletteCandidate;
use crate::tui::theme::Theme;
use crate::tui::ui_transcript::wrap_lines_to_width;

const MAX_PALETTE_ROWS: usize = 7;

pub(crate) fn compute_slash_palette_height(candidates_len: usize, available: u16) -> u16 {
    if candidates_len == 0 || available < 4 {
        return 0;
    }
    let rows = candidates_len.min(MAX_PALETTE_ROWS) as u16;
    rows.saturating_add(2).min(available)
}

pub(crate) fn render_slash_palette(
    frame: &mut Frame,
    area: Rect,
    candidates: &[PaletteCandidate],
    selected: usize,
    theme: Theme,
) {
    if area.width < 4 || area.height < 3 || candidates.is_empty() {
        return;
    }
    let inner_height = area.height.saturating_sub(2) as usize;
    let inner_width = area.width.saturating_sub(2) as usize;
    if inner_height == 0 || inner_width == 0 {
        return;
    }

    let clamped_sel = selected.min(candidates.len().saturating_sub(1));
    let scroll = clamped_sel.saturating_add(1).saturating_sub(inner_height);
    let visible = &candidates[scroll..candidates.len().min(scroll + inner_height)];

    let cmd_col_width = candidates
        .iter()
        .map(|c| c.label.chars().count())
        .max()
        .unwrap_or(10)
        .clamp(10, inner_width.saturating_sub(8).max(10));

    let mut lines = Vec::with_capacity(visible.len());
    for (offset, cand) in visible.iter().enumerate() {
        let idx = scroll + offset;
        let is_selected = idx == clamped_sel;
        let prefix = if is_selected { "▸ " } else { "  " };
        let padded_cmd = format!("{:<width$}", cand.label, width = cmd_col_width);
        let desc_budget = inner_width.saturating_sub(cmd_col_width + 4);
        let desc = compact_one_line(&cand.description, desc_budget);

        if is_selected {
            let row = pad_to_width(&format!("{prefix}{padded_cmd}  {desc}"), inner_width);
            lines.push(Line::styled(row, theme.selected_row()));
        } else {
            lines.push(Line::from(vec![
                Span::raw(prefix),
                Span::styled(padded_cmd, theme.accent_bold()),
                Span::raw("  "),
                Span::styled(desc, theme.muted()),
            ]));
        }
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border_slash())
        .title(Span::styled(" Commands ", theme.accent_bold()));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

pub(crate) fn compute_approval_card_height(total_height: u16) -> u16 {
    if total_height < 8 {
        return total_height.saturating_sub(2).max(3);
    }
    let half = (total_height * 55) / 100;
    half.clamp(8, total_height.saturating_sub(4).max(8))
}

pub(crate) fn render_approval_card(
    frame: &mut Frame,
    area: Rect,
    approval: &mut PendingApproval,
    queue_len: usize,
    theme: Theme,
) {
    if area.width < 6 || area.height < 4 {
        return;
    }

    let queue_suffix = if queue_len > 1 {
        format!(" (1/{queue_len})")
    } else {
        String::new()
    };
    let title = format!(
        " Approval · {}{queue_suffix} ",
        sanitize_terminal_text(&approval.tool_name)
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border_approval())
        .title(Span::styled(title, theme.tool_running()));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let footer_rows = if approval.hint.is_some() { 3 } else { 2 };
    let body_rows = inner.height.saturating_sub(footer_rows);
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(body_rows),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

    // 预览正文区域（Diff / Command / Generic），支持滚动。
    let mut preview_lines: Vec<Line<'static>> = Vec::new();
    match &approval.preview {
        ApprovalPreview::Diff { path, unified_diff } => {
            preview_lines.push(Line::from(vec![
                Span::styled("File ", theme.muted()),
                Span::styled(sanitize_terminal_text(path), theme.accent_bold()),
            ]));
            preview_lines.push(Line::raw(""));
            let clean_diff = sanitize_terminal_text(unified_diff);
            for diff_line in clean_diff.lines() {
                let style = if diff_line.starts_with('+') && !diff_line.starts_with("+++") {
                    theme.diff_add()
                } else if diff_line.starts_with('-') && !diff_line.starts_with("---") {
                    theme.diff_del()
                } else if diff_line.starts_with("@@") {
                    theme.diff_hunk()
                } else if diff_line.starts_with("---") || diff_line.starts_with("+++") {
                    theme.muted()
                } else {
                    Style::default()
                };
                preview_lines.push(Line::styled(diff_line.to_owned(), style));
            }
        }
        ApprovalPreview::Command { command, workdir } => {
            if let Some(dir) = workdir {
                preview_lines.push(Line::from(vec![
                    Span::styled("Workdir ", theme.muted()),
                    Span::styled(sanitize_terminal_text(dir), theme.accent()),
                ]));
            }
            preview_lines.push(Line::from(vec![
                Span::styled("$ ", theme.tool_running()),
                Span::styled(
                    sanitize_terminal_text(command),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        ApprovalPreview::Generic { summary } => {
            let clean = sanitize_terminal_text(summary);
            for line in clean.lines() {
                preview_lines.push(Line::raw(line.to_owned()));
            }
        }
    }

    let body_height = sections[0].height as usize;
    let body_width = sections[0].width as usize;
    let wrapped = wrap_lines_to_width(preview_lines, body_width.max(1));
    let total_rows = wrapped.len();
    let max_scroll = total_rows.saturating_sub(body_height);
    approval.scroll = approval.scroll.min(max_scroll);
    let scroll_top = approval.scroll;
    let visible_end = scroll_top.saturating_add(body_height).min(total_rows);
    let visible_body = if body_height == 0 || scroll_top >= total_rows {
        Vec::new()
    } else {
        wrapped[scroll_top..visible_end].to_vec()
    };
    frame.render_widget(Paragraph::new(visible_body), sections[0]);

    // 分隔线 + 滚动位置提示。
    let scroll_label = if max_scroll > 0 {
        format!(
            " {}/{} (↑/↓ scroll) ",
            scroll_top.saturating_add(1),
            max_scroll.saturating_add(1)
        )
    } else {
        String::new()
    };
    let rule_len = (sections[1].width as usize).saturating_sub(scroll_label.chars().count());
    let divider = Line::from(vec![
        Span::styled("─".repeat(rule_len), theme.rule()),
        Span::styled(scroll_label, theme.muted()),
    ]);
    frame.render_widget(Paragraph::new(divider), sections[1]);

    // 底部操作栏：普通按钮选择或拒绝理由输入。
    if approval.reason_mode {
        let prompt = "Deny reason: ";
        let clean_reason = sanitize_terminal_text(&approval.reason_input);
        let mut lines = vec![Line::from(vec![
            Span::styled(prompt, theme.tool_err()),
            if clean_reason.is_empty() {
                Span::styled(
                    "explain why (Enter to send, Esc to go back)",
                    theme.placeholder(),
                )
            } else {
                Span::raw(clean_reason)
            },
        ])];
        if sections[2].height >= 2 {
            lines.push(Line::styled(
                "Enter deny & send feedback · Esc back to choices",
                theme.muted(),
            ));
        }
        frame.render_widget(Paragraph::new(lines), sections[2]);

        let prefix_cols = Span::raw(prompt).width();
        let cursor_byte = approval.reason_cursor.min(approval.reason_input.len());
        let typed_cols = Span::raw(sanitize_terminal_text(
            &approval.reason_input[..cursor_byte],
        ))
        .width();
        let cx = sections[2]
            .x
            .saturating_add(prefix_cols.min(u16::MAX as usize) as u16)
            .saturating_add(typed_cols.min(u16::MAX as usize) as u16)
            .min(
                sections[2]
                    .x
                    .saturating_add(sections[2].width.saturating_sub(1)),
            );
        frame.set_cursor_position((cx, sections[2].y));
    } else {
        let mut action_spans = Vec::new();
        for (idx, action) in approval.available_actions().into_iter().enumerate() {
            if idx > 0 {
                action_spans.push(Span::raw("  "));
            }
            let (label, is_danger, is_ok) = match action {
                ApprovalAction::AllowOnce => (" [y] Allow once ", false, true),
                ApprovalAction::AllowSession => (" [Shift+A] Allow session ", false, true),
                ApprovalAction::Deny => (" [n] Deny ", true, false),
                ApprovalAction::DenyWithReason => (" [d] Feedback ", true, false),
            };
            let style = if action == approval.selected {
                if is_danger {
                    theme.selected_danger()
                } else if is_ok {
                    theme.selected_ok()
                } else {
                    theme.selected_row()
                }
            } else {
                theme.muted()
            };
            action_spans.push(Span::styled(label, style));
        }

        let mut footer_lines = vec![Line::from(action_spans)];
        if let Some(hint) = &approval.hint {
            footer_lines.push(Line::styled(
                sanitize_terminal_text(hint),
                theme.notice(false),
            ));
        }
        frame.render_widget(Paragraph::new(footer_lines), sections[2]);
    }
}

pub(crate) fn compute_tree_picker_height(node_count: usize, total_height: u16) -> u16 {
    if node_count == 0 || total_height < 6 {
        return 0;
    }
    let desired = (node_count.min(12) as u16).saturating_add(3);
    desired.min(total_height.saturating_sub(4).max(5))
}

pub(crate) fn render_tree_picker(
    frame: &mut Frame,
    area: Rect,
    picker: &mut TreePickerState,
    theme: Theme,
) {
    if area.width < 6 || area.height < 4 || picker.nodes.is_empty() {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border_slash())
        .title(Span::styled(
            format!(" Session Branches ({}) ", picker.nodes.len()),
            theme.accent_bold(),
        ));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let list_height = inner.height.saturating_sub(1) as usize;
    let selected = picker.selected.min(picker.nodes.len().saturating_sub(1));
    picker.selected = selected;
    if selected < picker.scroll {
        picker.scroll = selected;
    } else if list_height > 0 && selected >= picker.scroll + list_height {
        picker.scroll = selected + 1 - list_height;
    }

    let mut lines = Vec::with_capacity(inner.height as usize);
    let end = (picker.scroll + list_height).min(picker.nodes.len());
    for (idx, node) in picker.nodes[picker.scroll..end].iter().enumerate() {
        let abs_idx = picker.scroll + idx;
        let is_selected = abs_idx == selected;
        let cursor = if is_selected { "▸ " } else { "  " };
        let head_mark = if node.is_head { "● " } else { "○ " };
        let parent = node
            .parent_id
            .as_ref()
            .map(|p| p.as_str())
            .unwrap_or("root");
        let tag = if node.is_compaction { " [compact]" } else { "" };
        let header = format!(
            "{cursor}{head_mark}{} ← {parent}{tag}  ",
            sanitize_terminal_text(node.id.as_str())
        );
        let preview_budget = (inner.width as usize).saturating_sub(header.chars().count());
        let preview = compact_one_line(&node.preview, preview_budget);

        if is_selected {
            lines.push(Line::styled(
                pad_to_width(&format!("{header}{preview}"), inner.width as usize),
                theme.selected_row(),
            ));
        } else {
            lines.push(Line::from(vec![
                Span::raw(cursor),
                Span::styled(
                    head_mark,
                    if node.is_head {
                        theme.tool_ok()
                    } else {
                        theme.muted()
                    },
                ),
                Span::styled(
                    sanitize_terminal_text(node.id.as_str()),
                    theme.accent_bold(),
                ),
                Span::styled(format!(" ← {parent}{tag}  "), theme.muted()),
                Span::raw(preview),
            ]));
        }
    }

    if inner.height >= 2 {
        lines.push(Line::styled(
            "↑/↓ navigate · Enter switch branch (fork) · Esc close",
            theme.muted(),
        ));
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

pub(crate) fn render_help_overlay(frame: &mut Frame, theme: Theme) {
    let area = frame.area();
    if area.width < 20 || area.height < 10 {
        return;
    }
    let width = area.width.saturating_sub(6).clamp(20, 74);
    let height = area.height.saturating_sub(4).clamp(10, 24);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    let popup = Rect::new(x, y, width, height);

    frame.render_widget(Clear, popup);

    let sections: &[(&str, &[(&str, &str)])] = &[
        (
            "Messaging & Flow",
            &[
                ("Enter", "Send prompt (idle) · Queue follow-up (busy)"),
                ("Alt+Enter / Ctrl+Enter", "Steer active turn immediately"),
                ("Shift+Enter / Ctrl+J / \\+Enter", "Insert newline"),
                ("Esc", "Close panel · Cancel active turn · Jump to bottom"),
                ("Ctrl+C", "Clear input / Cancel turn · Press twice to quit"),
                ("Ctrl+D", "Quit immediately when idle with empty input"),
            ],
        ),
        (
            "Editing & Navigation",
            &[
                ("Ctrl+A / Ctrl+E", "Move to line start / line end"),
                ("Alt+B / Alt+F (Alt+←/→)", "Move backward / forward by word"),
                ("Ctrl+W / Alt+D", "Delete previous / next word"),
                ("Ctrl+U / Ctrl+K", "Kill to line start / line end"),
                ("Wheel / Shift+↑↓ / PgUp·PgDn", "Scroll transcript"),
                (
                    "Shift+Tab / Ctrl+T / Ctrl+O",
                    "Cycle mode · Thinking · Tool outputs",
                ),
            ],
        ),
        (
            "Slash Commands",
            &[
                ("/help", "Open this shortcuts & commands reference"),
                ("/mode <default|auto-edit|yolo>", "Switch permission mode"),
                (
                    "/tree · /fork <id>",
                    "Browse branches interactively or fork by ID",
                ),
                (
                    "/compact · /clear · /quit",
                    "Compact context · Clear view · Exit",
                ),
            ],
        ),
    ];

    let mut lines: Vec<Line<'static>> = Vec::new();
    for (idx, (heading, rows)) in sections.iter().enumerate() {
        if idx > 0 {
            lines.push(Line::raw(""));
        }
        lines.push(Line::styled((*heading).to_owned(), theme.accent_bold()));
        for (key, desc) in *rows {
            lines.push(Line::from(vec![
                Span::styled(format!("  {key:<31}"), theme.key_hint()),
                Span::styled((*desc).to_owned(), theme.muted()),
            ]));
        }
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border_slash())
        .title(Span::styled(" Help · Esc to close ", theme.accent_bold()));
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

fn pad_to_width(text: &str, target_width: usize) -> String {
    let w = Span::raw(text).width();
    if w >= target_width {
        text.to_owned()
    } else {
        format!("{text}{}", " ".repeat(target_width - w))
    }
}
