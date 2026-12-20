use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::tui::app::{AppState, ApprovalModal, ToolStatus, TranscriptItem};

/// Renders the single-column streaming TUI layout, status bar, composer, and modal.
pub fn render(frame: &mut Frame, app: &mut AppState) {
    let area = frame.area();
    if area.width < 10 || area.height < 6 {
        let msg = Paragraph::new("Terminal too small for Oops TUI");
        frame.render_widget(msg, area);
        return;
    }

    let composer_lines = app.composer.text().lines().count().clamp(1, 4) as u16;
    let composer_height = (composer_lines + 2).min(area.height.saturating_sub(4).max(3));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(composer_height),
            Constraint::Length(1),
        ])
        .split(area);

    render_status_bar(frame, chunks[0], app);
    render_transcript(frame, chunks[1], app);
    render_composer(frame, chunks[2], app);
    render_footer(frame, chunks[3], app);

    if let Some(modal) = &app.approval_modal {
        render_approval_modal(frame, area, modal);
    }
}

fn render_status_bar(frame: &mut Frame, area: Rect, app: &AppState) {
    let (state_label, state_color) = if app.approval_modal.is_some() {
        ("APPROVAL", Color::Yellow)
    } else if app.busy {
        ("WORKING", Color::Cyan)
    } else {
        ("IDLE", Color::Green)
    };

    let session_short = app
        .session_id
        .as_ref()
        .map(|id| id.as_str().chars().take(8).collect::<String>())
        .unwrap_or_else(|| "starting".to_string());

    let mut spans = vec![
        Span::styled(
            " Oops ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("{}:{}", app.provider_label, app.model),
            Style::default().fg(Color::White),
        ),
        Span::styled(" | ", Style::default().fg(Color::DarkGray)),
        Span::styled(&app.workspace_label, Style::default().fg(Color::Blue)),
        Span::styled(" | ", Style::default().fg(Color::DarkGray)),
        Span::styled(session_short, Style::default().fg(Color::DarkGray)),
        Span::styled(" | ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            state_label,
            Style::default()
                .fg(state_color)
                .add_modifier(Modifier::BOLD),
        ),
    ];

    if app.yolo {
        spans.push(Span::styled(
            " [YOLO]",
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let bar = Paragraph::new(Line::from(spans));
    frame.render_widget(bar, area);
}

fn render_transcript(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(Style::default().fg(Color::DarkGray));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let lines = build_transcript_lines(&app.transcript);
    let total_visual_lines = count_wrapped_lines(&lines, inner.width);
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });

    let max_scroll = total_visual_lines.saturating_sub(inner.height);
    app.max_scroll = max_scroll;
    if app.follow_tail || app.scroll_offset > max_scroll {
        app.scroll_offset = max_scroll;
    }

    frame.render_widget(paragraph.scroll((app.scroll_offset, 0)), inner);
}

fn count_wrapped_lines(lines: &[Line<'_>], width: u16) -> u16 {
    let w = width.max(1) as usize;
    let total: usize = lines
        .iter()
        .map(|line| line.width().max(1).div_ceil(w))
        .sum();
    u16::try_from(total).unwrap_or(u16::MAX)
}

fn build_transcript_lines(items: &[TranscriptItem]) -> Vec<Line<'static>> {
    if items.is_empty() {
        return vec![
            Line::from(""),
            Line::from(Span::styled(
                "Ready. Type a prompt below and press Enter.",
                Style::default().fg(Color::DarkGray),
            )),
        ];
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    for item in items {
        match item {
            TranscriptItem::User(text) => {
                lines.push(Line::from(Span::styled(
                    "You",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )));
                for line in text.lines() {
                    lines.push(Line::from(line.to_string()));
                }
                lines.push(Line::from(""));
            }
            TranscriptItem::Assistant(text) => {
                lines.push(Line::from(Span::styled(
                    "Oops",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                )));
                for line in text.lines() {
                    lines.push(Line::from(line.to_string()));
                }
                lines.push(Line::from(""));
            }
            TranscriptItem::Tool {
                summary,
                diff_preview,
                output,
                status,
                expanded,
                ..
            } => {
                let arrow = if *expanded { "▾" } else { "▸" };
                let (badge, badge_color) = match status {
                    ToolStatus::Running => ("running", Color::Yellow),
                    ToolStatus::Succeeded => ("ok", Color::Green),
                    ToolStatus::Failed => ("err", Color::Red),
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("{arrow} "), Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!("[{badge}] "),
                        Style::default()
                            .fg(badge_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(summary.clone(), Style::default().fg(Color::White)),
                ]));

                if *expanded {
                    if let Some(diff) = diff_preview {
                        for diff_line in diff.lines() {
                            lines.push(style_diff_line(diff_line));
                        }
                    }
                    if !output.is_empty() {
                        for out_line in output.lines().take(40) {
                            lines.push(Line::from(Span::styled(
                                format!("  {out_line}"),
                                Style::default().fg(Color::DarkGray),
                            )));
                        }
                    }
                }
                lines.push(Line::from(""));
            }
            TranscriptItem::Error(reason) => {
                lines.push(Line::from(vec![
                    Span::styled(
                        "Error: ",
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(reason.clone(), Style::default().fg(Color::Red)),
                ]));
                lines.push(Line::from(""));
            }
        }
    }
    lines
}

fn style_diff_line(line: &str) -> Line<'static> {
    let style = if line.starts_with('+') && !line.starts_with("+++") {
        Style::default().fg(Color::Green)
    } else if line.starts_with('-') && !line.starts_with("---") {
        Style::default().fg(Color::Red)
    } else if line.starts_with("@@") {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    Line::from(Span::styled(format!("  {line}"), style))
}

fn render_composer(frame: &mut Frame, area: Rect, app: &AppState) {
    let title = if app.busy {
        " Prompt (working — Ctrl+C to cancel) "
    } else {
        " Prompt "
    };
    let border_color = if app.approval_modal.is_some() {
        Color::DarkGray
    } else if app.busy {
        Color::Yellow
    } else {
        Color::Cyan
    };

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color));
    let inner = block.inner(area);

    let text = if app.composer.text().is_empty() && !app.busy {
        Paragraph::new(Span::styled(
            "Ask Oops to inspect, edit, or run commands...",
            Style::default().fg(Color::DarkGray),
        ))
    } else {
        Paragraph::new(app.composer.text())
    }
    .block(block)
    .wrap(Wrap { trim: false });

    frame.render_widget(text, area);

    if app.approval_modal.is_none() && inner.width > 0 && inner.height > 0 {
        let before_cursor = &app.composer.text()[..app.composer.cursor_byte()];
        let (row, col) = compute_cursor_offset(before_cursor, inner.width);
        let cx = inner.x + col.min(inner.width.saturating_sub(1));
        let cy = inner.y + row.min(inner.height.saturating_sub(1));
        frame.set_cursor_position(Position::new(cx, cy));
    }
}

fn compute_cursor_offset(before_cursor: &str, width: u16) -> (u16, u16) {
    let max_w = width.max(1) as usize;
    let mut row: usize = 0;
    let mut col: usize = 0;

    for ch in before_cursor.chars() {
        if ch == '\n' {
            row += 1;
            col = 0;
            continue;
        }
        let ch_w = UnicodeWidthStr::width(ch.encode_utf8(&mut [0; 4])).max(1);
        if col + ch_w > max_w {
            row += 1;
            col = ch_w;
        } else {
            col += ch_w;
        }
    }

    (row as u16, col as u16)
}

fn render_footer(frame: &mut Frame, area: Rect, app: &AppState) {
    let hint = if app.approval_modal.is_some() {
        " [a] Allow once · [s] Allow session · [d/Esc] Deny · [↑/↓] Scroll · [Ctrl+C] Cancel "
    } else {
        " Enter send · Ctrl+J newline · Ctrl+T toggle tools · PgUp/PgDn scroll · Ctrl+C cancel/quit "
    };
    let footer = Paragraph::new(Span::styled(hint, Style::default().fg(Color::DarkGray)));
    frame.render_widget(footer, area);
}

fn render_approval_modal(frame: &mut Frame, area: Rect, modal: &ApprovalModal) {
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

    let block = Block::default()
        .title(" Approval Required ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    if inner.width == 0 || inner.height < 2 {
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

    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            format!("[{:?}] ", modal.request.tool).to_ascii_lowercase(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            modal.request.summary.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    frame.render_widget(header, sections[0]);

    let body_lines: Vec<Line<'static>> = match &modal.request.diff_preview {
        Some(diff) => diff.lines().map(style_diff_line).collect(),
        None => vec![Line::from(Span::styled(
            "Approve execution of this action in the current workspace?",
            Style::default().fg(Color::DarkGray),
        ))],
    };
    let body = Paragraph::new(body_lines)
        .wrap(Wrap { trim: false })
        .scroll((modal.scroll, 0));
    frame.render_widget(body, sections[1]);

    let actions = Paragraph::new(Line::from(vec![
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
        Span::raw(" Allow session  "),
        Span::styled(
            "[d]",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" Deny"),
    ]));
    frame.render_widget(actions, sections[2]);
}
