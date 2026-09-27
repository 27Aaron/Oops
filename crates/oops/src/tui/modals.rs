use oops_agent::SessionSummary;
use oops_proto::{ApprovalRequest, CheckpointSummary};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::tui::completion::CompletionPopup;
use crate::tui::composer::LineInput;
use crate::tui::markdown::{ExtractedCodeBlock, render_markdown_lines};
use crate::tui::slash::{SHORTCUT_HELP_ROWS, SLASH_COMMANDS};
use crate::tui::ui::{strip_ansi_escapes, style_diff_line, wrap_styled_lines};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RewindModal {
    pub(super) checkpoints: Vec<CheckpointSummary>,
    pub(super) selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionsModal {
    pub(super) sessions: Vec<SessionSummary>,
    pub(super) selected: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct HelpModal {
    pub(super) scroll: usize,
    pub(super) max_scroll: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CopyModal {
    pub(super) entries: Vec<ExtractedCodeBlock>,
    pub(super) selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ApprovalModal {
    pub(super) request: ApprovalRequest,
    pub(super) scroll: usize,
    pub(super) max_scroll: usize,
    pub(super) feedback_mode: bool,
    pub(super) feedback_input: LineInput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PlanApprovalModal {
    pub(super) plan_text: String,
    pub(super) scroll: usize,
    pub(super) max_scroll: usize,
    pub(super) feedback_mode: bool,
    pub(super) feedback_input: LineInput,
}

const MAX_COMPLETION_POPUP_ROWS: u16 = 8;

pub(super) fn render_approval_modal(
    frame: &mut Frame,
    area: Rect,
    modal: &mut ApprovalModal,
    workspace_label: &str,
) {
    let popup_w = (area.width.saturating_mul(85) / 100)
        .max(24)
        .min(area.width.saturating_sub(2).max(1));
    let popup_h = (area.height.saturating_mul(75) / 100)
        .max(7)
        .min(area.height.saturating_sub(2).max(1));
    let x = area.x + area.width.saturating_sub(popup_w) / 2;
    let y = area.y + area.height.saturating_sub(popup_h) / 2;
    let popup_area = Rect::new(x, y, popup_w, popup_h);

    frame.render_widget(Clear, popup_area);

    let border_style = Style::default().fg(Color::Yellow);
    let inner = Block::default().borders(Borders::ALL).inner(popup_area);
    if inner.width == 0 || inner.height < 2 {
        let block = Block::default()
            .title(" Approval Required ")
            .borders(Borders::ALL)
            .border_style(border_style);
        frame.render_widget(block, popup_area);
        return;
    }

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let summary_text = if modal.request.command.is_some() {
        crate::sanitize_command_line(&modal.request.summary, true)
    } else {
        strip_ansi_escapes(&modal.request.summary)
    };
    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            format!("[{:?}] ", modal.request.tool).to_ascii_lowercase(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            summary_text,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
    ]));

    let body_lines: Vec<Line<'_>> = if let Some(diff) = &modal.request.diff_preview {
        diff.lines().map(style_diff_line).collect()
    } else if let Some(command) = &modal.request.command {
        let mut lines = vec![Line::from(vec![
            Span::styled("cwd: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                workspace_label.to_string(),
                Style::default().fg(Color::Cyan),
            ),
        ])];
        lines.extend(style_command_preview(command));
        lines
    } else {
        vec![Line::from(Span::styled(
            "Approve execution of this action in the current workspace?",
            Style::default().fg(Color::DarkGray),
        ))]
    };
    let wrapped_body = wrap_styled_lines(body_lines, sections[1].width as usize);
    let total_rows = wrapped_body.len();
    let visible_rows = sections[1].height as usize;
    modal.max_scroll = total_rows.saturating_sub(visible_rows);
    if modal.scroll > modal.max_scroll {
        modal.scroll = modal.max_scroll;
    }

    let title = if modal.max_scroll > 0 && visible_rows > 0 {
        let start = modal.scroll.saturating_add(1).min(total_rows);
        let end = modal.scroll.saturating_add(visible_rows).min(total_rows);
        format!(" Approval Required ({start}-{end}/{total_rows} ↑/↓) ")
    } else {
        " Approval Required ".to_string()
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(border_style);
    frame.render_widget(block, popup_area);
    frame.render_widget(header, sections[0]);

    let visible_body: Vec<Line<'_>> = wrapped_body
        .into_iter()
        .skip(modal.scroll)
        .take(visible_rows)
        .collect();
    frame.render_widget(Paragraph::new(visible_body), sections[1]);

    let actions = if modal.feedback_mode {
        let prefix = "Deny reason: ";
        let hint = " (Enter send / Esc back)";
        let total_w = sections[2].width as usize;
        let show_hint = total_w >= prefix.len() + hint.len() + 6;
        let reserved = prefix.len() + if show_hint { hint.len() } else { 0 };
        let avail = total_w.saturating_sub(reserved);
        let raw_text = modal.feedback_input.text();
        let cursor_byte = modal.feedback_input.cursor_byte().min(raw_text.len());
        let (before_cursor, after_cursor) =
            slice_line_input_window(raw_text, cursor_byte, avail.saturating_sub(1));

        let mut spans = vec![
            Span::styled(
                prefix,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(before_cursor, Style::default().fg(Color::White)),
            Span::styled(
                "▏",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(after_cursor, Style::default().fg(Color::White)),
        ];
        if show_hint {
            spans.push(Span::styled(hint, Style::default().fg(Color::DarkGray)));
        }
        Paragraph::new(Line::from(spans))
    } else {
        Paragraph::new(Line::from(vec![
            Span::styled(
                "[a]",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Allow once  "),
            Span::styled(
                "[s]",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Session  "),
            Span::styled(
                "[p]",
                Style::default()
                    .fg(Color::Blue)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Project  "),
            Span::styled(
                "[d]",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Deny  "),
            Span::styled(
                "[r]",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Deny+reason"),
        ]))
    };
    frame.render_widget(actions, sections[2]);
}

pub(super) fn render_plan_approval_modal(
    frame: &mut Frame,
    area: Rect,
    modal: &mut PlanApprovalModal,
) {
    let popup_w = (area.width.saturating_mul(85) / 100)
        .max(30)
        .min(area.width.saturating_sub(2).max(1));
    let popup_h = (area.height.saturating_mul(75) / 100)
        .max(8)
        .min(area.height.saturating_sub(2).max(1));
    let x = area.x + area.width.saturating_sub(popup_w) / 2;
    let y = area.y + area.height.saturating_sub(popup_h) / 2;
    let popup_area = Rect::new(x, y, popup_w, popup_h);

    frame.render_widget(Clear, popup_area);

    let border_style = Style::default().fg(Color::Cyan);
    let inner = Block::default().borders(Borders::ALL).inner(popup_area);
    if inner.width == 0 || inner.height < 2 {
        let block = Block::default()
            .title(" Plan Ready ")
            .borders(Borders::ALL)
            .border_style(border_style);
        frame.render_widget(block, popup_area);
        return;
    }

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let body_lines = render_markdown_lines(&modal.plan_text);
    let wrapped_body = wrap_styled_lines(body_lines, sections[0].width as usize);
    let total_rows = wrapped_body.len();
    let visible_rows = sections[0].height as usize;
    modal.max_scroll = total_rows.saturating_sub(visible_rows);
    if modal.scroll > modal.max_scroll {
        modal.scroll = modal.max_scroll;
    }

    let title = if modal.max_scroll > 0 && visible_rows > 0 {
        let start = modal.scroll.saturating_add(1).min(total_rows);
        let end = modal.scroll.saturating_add(visible_rows).min(total_rows);
        format!(" Plan Ready ({start}-{end}/{total_rows} ↑/↓) ")
    } else {
        " Plan Ready — Review & Approve ".to_string()
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(border_style);
    frame.render_widget(block, popup_area);

    let visible_body: Vec<Line<'_>> = wrapped_body
        .into_iter()
        .skip(modal.scroll)
        .take(visible_rows)
        .collect();
    frame.render_widget(Paragraph::new(visible_body), sections[0]);

    let actions = if modal.feedback_mode {
        let prefix = "Revise plan: ";
        let hint = " (Enter send / Esc back)";
        let total_w = sections[1].width as usize;
        let show_hint = total_w >= prefix.len() + hint.len() + 6;
        let reserved = prefix.len() + if show_hint { hint.len() } else { 0 };
        let avail = total_w.saturating_sub(reserved);
        let raw_text = modal.feedback_input.text();
        let cursor_byte = modal.feedback_input.cursor_byte().min(raw_text.len());
        let (before_cursor, after_cursor) =
            slice_line_input_window(raw_text, cursor_byte, avail.saturating_sub(1));

        let mut spans = vec![
            Span::styled(
                prefix,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(before_cursor, Style::default().fg(Color::White)),
            Span::styled(
                "▏",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(after_cursor, Style::default().fg(Color::White)),
        ];
        if show_hint {
            spans.push(Span::styled(hint, Style::default().fg(Color::DarkGray)));
        }
        Paragraph::new(Line::from(spans))
    } else {
        Paragraph::new(Line::from(vec![
            Span::styled(
                "[a]",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Approve (default)  "),
            Span::styled(
                "[e]",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Approve (accept-edits)  "),
            Span::styled(
                "[r]",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Revise  "),
            Span::styled("[Esc]", Style::default().fg(Color::DarkGray)),
            Span::raw(" Stay in plan"),
        ]))
    };
    frame.render_widget(actions, sections[1]);
}

pub(super) fn render_rewind_modal(frame: &mut Frame, area: Rect, modal: &RewindModal) {
    let popup_w = (area.width.saturating_mul(85) / 100)
        .max(32)
        .min(area.width.saturating_sub(2).max(1));
    let popup_h = (area.height.saturating_mul(70) / 100)
        .max(8)
        .min(area.height.saturating_sub(2).max(1));
    let x = area.x + area.width.saturating_sub(popup_w) / 2;
    let y = area.y + area.height.saturating_sub(popup_h) / 2;
    let popup_area = Rect::new(x, y, popup_w, popup_h);

    frame.render_widget(Clear, popup_area);

    let block = Block::default()
        .title(" Rewind Checkpoint (↑/↓ select | [b] Both | [f] Files | [c] Chat | Esc) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let show_bash_warning = modal
        .checkpoints
        .get(modal.selected)
        .is_some_and(|sel| sel.had_bash_after);
    let inner_h = inner.height as usize;
    let reserve_warning = if show_bash_warning && inner_h > 2 {
        2
    } else if show_bash_warning && inner_h > 1 {
        1
    } else {
        0
    };
    let visible_rows = inner_h.saturating_sub(reserve_warning).max(1);
    let start = modal
        .selected
        .saturating_sub(visible_rows.saturating_sub(1));

    let mut lines: Vec<Line<'_>> = Vec::with_capacity(visible_rows + reserve_warning);
    for (idx, cp) in modal
        .checkpoints
        .iter()
        .enumerate()
        .skip(start)
        .take(visible_rows)
    {
        let is_selected = idx == modal.selected;
        let marker = if is_selected { "▶ " } else { "  " };
        let style = if is_selected {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        let mut suffix = String::new();
        if !cp.modified_files_after.is_empty() {
            suffix.push_str(&format!(" [{} files after]", cp.modified_files_after.len()));
        }
        if cp.had_bash_after {
            suffix.push_str(" [bash ran after!]");
        }
        let clean_preview = strip_ansi_escapes(&cp.prompt_preview);
        lines.push(Line::from(vec![
            Span::styled(marker, style),
            Span::styled(
                format!("#{} {} — {clean_preview}", cp.turn_index, cp.turn_id),
                style,
            ),
            Span::styled(suffix, Style::default().fg(Color::DarkGray)),
        ]));
    }
    if show_bash_warning && reserve_warning > 0 {
        if reserve_warning >= 2 {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(Span::styled(
            "Warning: bash commands executed after this checkpoint cannot be auto-reverted.",
            Style::default().fg(Color::Red),
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

pub(super) fn render_sessions_modal(
    frame: &mut Frame,
    area: Rect,
    modal: &SessionsModal,
    active_session_id: Option<&oops_proto::SessionId>,
) {
    let popup_w = area.width.saturating_sub(6).clamp(24, 92).min(area.width);
    let popup_h = area.height.saturating_sub(4).clamp(6, 18).min(area.height);
    let popup_x = area.x + (area.width.saturating_sub(popup_w)) / 2;
    let popup_y = area.y + (area.height.saturating_sub(popup_h)) / 2;
    let popup_area = Rect::new(popup_x, popup_y, popup_w, popup_h);

    frame.render_widget(Clear, popup_area);
    let block = Block::default()
        .title(" Workspace Sessions (Enter: switch, Esc: close) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let visible_rows = inner.height as usize;
    let start = modal
        .selected
        .saturating_sub(visible_rows.saturating_sub(1));
    let mut lines = Vec::new();
    for (idx, item) in modal
        .sessions
        .iter()
        .enumerate()
        .skip(start)
        .take(visible_rows)
    {
        let is_selected = idx == modal.selected;
        let is_active = active_session_id == Some(&item.session_id);
        let short_id: String = item.session_id.as_str().chars().take(8).collect();
        let active_tag = if is_active { "*" } else { " " };
        let prompt = item.first_prompt.as_deref().unwrap_or("(empty)");
        let label = format!(
            "{active_tag} {short_id} ({}t, {}) {prompt}",
            item.completed_turns, item.model
        );
        let style = if is_selected {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        lines.push(Line::from(Span::styled(
            strip_ansi_escapes(&label).into_owned(),
            style,
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

pub(super) fn render_copy_modal(frame: &mut Frame, area: Rect, modal: &CopyModal) {
    let popup_w = area.width.saturating_sub(6).clamp(26, 88).min(area.width);
    let popup_h = (modal.entries.len().min(12) as u16 + 2)
        .clamp(4, 16)
        .min(area.height.saturating_sub(2).max(3));
    let popup_x = area.x + area.width.saturating_sub(popup_w) / 2;
    let popup_y = area.y + area.height.saturating_sub(popup_h) / 2;
    let popup_area = Rect::new(popup_x, popup_y, popup_w, popup_h);

    frame.render_widget(Clear, popup_area);
    let block = Block::default()
        .title(" Copy to Clipboard (Enter: copy, Esc: close) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let visible_rows = inner.height as usize;
    let start = modal
        .selected
        .saturating_sub(visible_rows.saturating_sub(1));
    let lines: Vec<Line<'_>> = modal
        .entries
        .iter()
        .enumerate()
        .skip(start)
        .take(visible_rows)
        .map(|(idx, entry)| {
            let style = if idx == modal.selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            Line::from(Span::styled(
                format!(" [{}] {}", idx + 1, strip_ansi_escapes(&entry.label)),
                style,
            ))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

pub(super) fn render_help_modal(frame: &mut Frame, area: Rect, modal: &mut HelpModal) {
    let popup_w = (area.width.saturating_mul(88) / 100)
        .clamp(30, 96)
        .min(area.width.saturating_sub(2).max(1));
    let popup_h = (area.height.saturating_mul(82) / 100)
        .clamp(8, 28)
        .min(area.height.saturating_sub(2).max(1));
    let x = area.x + area.width.saturating_sub(popup_w) / 2;
    let y = area.y + area.height.saturating_sub(popup_h) / 2;
    let popup_area = Rect::new(x, y, popup_w, popup_h);

    frame.render_widget(Clear, popup_area);
    let inner = Block::default().borders(Borders::ALL).inner(popup_area);
    if inner.width == 0 || inner.height == 0 {
        let block = Block::default()
            .title(" Help ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan));
        frame.render_widget(block, popup_area);
        return;
    }

    let mut logical_lines = vec![Line::from(Span::styled(
        "Slash Commands",
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ))];
    for spec in SLASH_COMMANDS {
        let mut left = spec.name.to_string();
        if let Some(hint) = spec.arg_hint {
            left.push(' ');
            left.push_str(hint);
        }
        let desc = if spec.aliases.is_empty() {
            spec.description.to_string()
        } else {
            format!("{} (alias: {})", spec.description, spec.aliases.join(", "))
        };
        logical_lines.push(Line::from(vec![
            Span::styled(format!("  {left:<26} "), Style::default().fg(Color::White)),
            Span::styled(desc, Style::default().fg(Color::DarkGray)),
        ]));
    }

    logical_lines.push(Line::from(""));
    logical_lines.push(Line::from(Span::styled(
        "Keyboard Shortcuts",
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )));
    for &(keys, desc) in SHORTCUT_HELP_ROWS {
        logical_lines.push(Line::from(vec![
            Span::styled(format!("  {keys:<32} "), Style::default().fg(Color::Yellow)),
            Span::styled(desc, Style::default().fg(Color::White)),
        ]));
    }

    let wrapped = wrap_styled_lines(logical_lines, inner.width as usize);
    let total = wrapped.len();
    let visible_rows = inner.height as usize;
    modal.max_scroll = total.saturating_sub(visible_rows);
    if modal.scroll > modal.max_scroll {
        modal.scroll = modal.max_scroll;
    }

    let title = if modal.max_scroll > 0 && visible_rows > 0 {
        let start = modal.scroll.saturating_add(1).min(total);
        let end = modal.scroll.saturating_add(visible_rows).min(total);
        format!(" Oops Help ({start}-{end}/{total} ↑/↓, ?/Esc: close) ")
    } else {
        " Oops Help (?/Esc/q: close) ".to_string()
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    frame.render_widget(block, popup_area);

    let visible: Vec<Line<'_>> = wrapped
        .into_iter()
        .skip(modal.scroll)
        .take(visible_rows)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

pub(super) fn render_completion_popup(
    frame: &mut Frame,
    composer_area: Rect,
    popup: &CompletionPopup,
) {
    let available_above = composer_area.y.saturating_sub(1);
    if available_above < 3 || composer_area.width < 12 {
        return;
    }

    let row_count = (popup.items.len().max(1) as u16).min(MAX_COMPLETION_POPUP_ROWS);
    let popup_h = (row_count + 2).min(available_above);
    let popup_w = composer_area.width.min(88);
    let popup_y = composer_area.y.saturating_sub(popup_h);
    let popup_area = Rect::new(composer_area.x, popup_y, popup_w, popup_h);

    frame.render_widget(Clear, popup_area);
    let block = Block::default()
        .title(popup.title.as_str())
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if popup.items.is_empty() {
        let empty = Paragraph::new(Span::styled(
            popup.empty_hint,
            Style::default().fg(Color::DarkGray),
        ));
        frame.render_widget(empty, inner);
        return;
    }

    let visible_rows = inner.height as usize;
    let start = popup
        .selected
        .saturating_sub(visible_rows.saturating_sub(1));
    let inner_w = inner.width as usize;
    let label_col_w = popup
        .items
        .iter()
        .map(|it| UnicodeWidthStr::width(it.label.as_str()))
        .max()
        .unwrap_or(12)
        .clamp(12, (inner_w / 2).max(12));

    let lines: Vec<Line<'_>> = popup
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(visible_rows)
        .map(|(idx, item)| {
            let is_selected = idx == popup.selected;
            let clean_label = strip_ansi_escapes(&item.label);
            let label_style = if is_selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            let detail_style = if is_selected {
                Style::default().fg(Color::Black).bg(Color::Cyan)
            } else {
                Style::default().fg(Color::DarkGray)
            };

            if let Some(detail) = &item.detail {
                let clean_detail = strip_ansi_escapes(detail);
                let label_w = UnicodeWidthStr::width(clean_label.as_ref());
                let pad = label_col_w.saturating_sub(label_w) + 2;
                let left_text = format!(" {clean_label}{}", " ".repeat(pad));
                let left_w = UnicodeWidthStr::width(left_text.as_str());
                let avail_detail = inner_w.saturating_sub(left_w + 1);
                if avail_detail > 3 {
                    let fitted = head_to_display_width(clean_detail.as_ref(), avail_detail);
                    Line::from(vec![
                        Span::styled(left_text, label_style),
                        Span::styled(fitted.to_string(), detail_style),
                    ])
                } else {
                    Line::from(Span::styled(format!(" {clean_label}"), label_style))
                }
            } else {
                Line::from(Span::styled(format!(" {clean_label}"), label_style))
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

fn style_command_preview(command: &str) -> Vec<Line<'_>> {
    let trimmed = command.strip_suffix('\n').unwrap_or(command);
    trimmed
        .split('\n')
        .map(|line| {
            let clean = crate::sanitize_command_line(line, true);
            Line::from(vec![
                Span::raw("  "),
                Span::styled(clean, Style::default().fg(Color::White)),
            ])
        })
        .collect()
}

fn slice_line_input_window(text: &str, cursor_byte: usize, max_width: usize) -> (String, String) {
    if max_width == 0 || text.is_empty() {
        return (String::new(), String::new());
    }
    let prefix = strip_ansi_escapes(&text[..cursor_byte]);
    let suffix = strip_ansi_escapes(&text[cursor_byte..]);
    let prefix_w = UnicodeWidthStr::width(prefix.as_ref());
    let suffix_w = UnicodeWidthStr::width(suffix.as_ref());

    if prefix_w + suffix_w <= max_width {
        return (prefix.into_owned(), suffix.into_owned());
    }

    let suffix_budget = (max_width / 3).min(suffix_w);
    let prefix_budget = max_width.saturating_sub(suffix_budget);
    let vis_prefix = if prefix_w <= prefix_budget {
        prefix.into_owned()
    } else if prefix_budget > 1 {
        format!(
            "…{}",
            tail_to_display_width(prefix.as_ref(), prefix_budget - 1)
        )
    } else {
        tail_to_display_width(prefix.as_ref(), prefix_budget).to_string()
    };
    let used_prefix = UnicodeWidthStr::width(vis_prefix.as_str());
    let rem = max_width.saturating_sub(used_prefix);
    let vis_suffix = if suffix_w <= rem {
        suffix.into_owned()
    } else if rem > 1 {
        format!("{}…", head_to_display_width(suffix.as_ref(), rem - 1))
    } else {
        head_to_display_width(suffix.as_ref(), rem).to_string()
    };
    (vis_prefix, vis_suffix)
}

fn head_to_display_width(text: &str, max_width: usize) -> &str {
    if max_width == 0 || text.is_empty() {
        return "";
    }
    let mut used = 0usize;
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let ch_w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + ch_w > max_width {
            break;
        }
        used += ch_w;
        end = idx + ch.len_utf8();
    }
    &text[..end]
}

fn tail_to_display_width(text: &str, max_width: usize) -> &str {
    if max_width == 0 || text.is_empty() {
        return "";
    }
    let mut used = 0usize;
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        let ch_w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + ch_w > max_width {
            break;
        }
        used += ch_w;
        start = idx;
    }
    &text[start..]
}
