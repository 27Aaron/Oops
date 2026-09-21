use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::tui::app::{ApprovalModal, SessionsModal};
use crate::tui::composer::MentionPopup;
use crate::tui::ui::{strip_ansi_escapes, style_diff_line, wrap_styled_lines};

const MAX_MENTION_POPUP_ROWS: u16 = 8;

pub(super) fn render_approval_modal(frame: &mut Frame, area: Rect, modal: &mut ApprovalModal) {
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
        style_command_preview(command)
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

pub(super) fn render_mention_popup(frame: &mut Frame, composer_area: Rect, popup: &MentionPopup) {
    let available_above = composer_area.y.saturating_sub(1);
    if available_above < 3 || composer_area.width < 12 {
        return;
    }

    let row_count = (popup.matches.len().max(1) as u16).min(MAX_MENTION_POPUP_ROWS);
    let popup_h = (row_count + 2).min(available_above);
    let popup_w = composer_area.width.min(72);
    let popup_y = composer_area.y.saturating_sub(popup_h);
    let popup_area = Rect::new(composer_area.x, popup_y, popup_w, popup_h);

    frame.render_widget(Clear, popup_area);
    let title = if popup.query.is_empty() {
        " @path (Tab/Enter: insert, Esc: close) ".to_string()
    } else {
        format!(" @{} (Tab/Enter: insert, Esc: close) ", popup.query)
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if popup.matches.is_empty() {
        let empty = Paragraph::new(Span::styled(
            "  No matching workspace files",
            Style::default().fg(Color::DarkGray),
        ));
        frame.render_widget(empty, inner);
        return;
    }

    let visible_rows = inner.height as usize;
    let start = popup
        .selected
        .saturating_sub(visible_rows.saturating_sub(1));
    let lines: Vec<Line<'_>> = popup
        .matches
        .iter()
        .enumerate()
        .skip(start)
        .take(visible_rows)
        .map(|(idx, path)| {
            let style = if idx == popup.selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            Line::from(Span::styled(
                format!(" @{}", strip_ansi_escapes(path)),
                style,
            ))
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
