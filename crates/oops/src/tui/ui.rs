use oops_proto::{ApprovalPreview, PermissionMode};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::tui::app::{App, PendingApproval, TranscriptItem};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn render(frame: &mut Frame, app: &App) {
    let input_lines = app.input.lines().count().clamp(1, 4) as u16;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(input_lines + 2),
            Constraint::Length(1),
        ])
        .split(frame.area());

    render_status_bar(frame, chunks[0], app);
    render_transcript(frame, chunks[1], app);
    render_input(frame, chunks[2], app);
    render_footer(frame, chunks[3], app);

    if let Some(approval) = app.current_approval() {
        render_approval_modal(frame, approval, app.pending_approvals.len());
    }
}

fn render_status_bar(frame: &mut Frame, area: Rect, app: &App) {
    let mode_color = match app.permission_mode {
        PermissionMode::Default => Color::Cyan,
        PermissionMode::AutoEdit => Color::Yellow,
        PermissionMode::Yolo => Color::Red,
    };
    let mut spans = vec![
        Span::styled(
            " oops ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(" {} ", app.model)),
        Span::styled(
            format!("[{}]", app.permission_mode),
            Style::default().fg(mode_color).add_modifier(Modifier::BOLD),
        ),
    ];

    if let Some(id) = app.session_id.as_ref() {
        spans.push(Span::styled(
            format!("  {id}"),
            Style::default().fg(Color::DarkGray),
        ));
    }

    if app.usage.input_tokens > 0 || app.usage.output_tokens > 0 {
        spans.push(Span::styled(
            format!(
                "  in:{} out:{} cache:{}",
                app.usage.input_tokens, app.usage.output_tokens, app.usage.cache_read_input_tokens
            ),
            Style::default().fg(Color::DarkGray),
        ));
    }

    if app.busy {
        let icon = SPINNER[app.spinner_tick % SPINNER.len()];
        spans.push(Span::styled(
            format!("  {icon} running"),
            Style::default().fg(Color::Yellow),
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_transcript(frame: &mut Frame, area: Rect, app: &App) {
    let mut lines: Vec<Line<'_>> = Vec::new();

    if app.transcript.is_empty() {
        lines.push(Line::styled(
            format!("Workspace: {}", app.workspace_display),
            Style::default().fg(Color::DarkGray),
        ));
        lines.push(Line::styled(
            "Type a prompt and press Enter to begin.",
            Style::default().fg(Color::DarkGray),
        ));
    }

    for item in &app.transcript {
        match item {
            TranscriptItem::User(text) => {
                for (i, line) in text.lines().enumerate() {
                    let prefix = if i == 0 { "you> " } else { "     " };
                    lines.push(Line::from(vec![
                        Span::styled(
                            prefix,
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(line.to_owned()),
                    ]));
                }
                lines.push(Line::raw(""));
            }
            TranscriptItem::Assistant { text, thinking } => {
                if app.show_thinking && !thinking.is_empty() {
                    for line in thinking.lines() {
                        lines.push(Line::styled(
                            format!("  {line}"),
                            Style::default()
                                .fg(Color::DarkGray)
                                .add_modifier(Modifier::ITALIC),
                        ));
                    }
                }
                for line in text.lines() {
                    lines.push(Line::raw(line.to_owned()));
                }
                lines.push(Line::raw(""));
            }
            TranscriptItem::Tool {
                name,
                input_json,
                output,
                is_error,
                ..
            } => {
                let (badge, color) = match output {
                    None => ("...", Color::Yellow),
                    Some(_) if *is_error => ("err", Color::Red),
                    Some(_) => ("ok", Color::Green),
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("[tool:{badge}] "),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(name.clone(), Style::default().add_modifier(Modifier::BOLD)),
                    Span::styled(
                        format!(" {}", compact_one_line(input_json, 80)),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]));
                if let Some(out) = output {
                    for preview_line in out.lines().take(6) {
                        lines.push(Line::styled(
                            format!("  {preview_line}"),
                            Style::default().fg(if *is_error {
                                Color::Red
                            } else {
                                Color::DarkGray
                            }),
                        ));
                    }
                    if out.lines().count() > 6 {
                        lines.push(Line::styled("  ...", Style::default().fg(Color::DarkGray)));
                    }
                }
            }
            TranscriptItem::Notice { text, is_error } => {
                let style = if *is_error {
                    Style::default().fg(Color::Red)
                } else {
                    Style::default().fg(Color::Yellow)
                };
                lines.push(Line::styled(format!("[{text}]"), style));
            }
        }
    }

    let inner_height = area.height.saturating_sub(2);
    let inner_width = area.width.saturating_sub(2).max(1) as usize;
    let total_rows: u16 = lines
        .iter()
        .map(|l| l.width().max(1).div_ceil(inner_width) as u16)
        .sum();
    let max_scroll = total_rows.saturating_sub(inner_height);
    let scroll_top = max_scroll.saturating_sub(app.scroll_from_bottom);

    let widget = Paragraph::new(lines)
        .block(Block::default().borders(Borders::ALL))
        .wrap(Wrap { trim: false })
        .scroll((scroll_top, 0));

    frame.render_widget(widget, area);
}

fn render_input(frame: &mut Frame, area: Rect, app: &App) {
    let title = if app.busy {
        " Input (running: Enter=steer, Alt+Enter=follow-up) "
    } else {
        " Input "
    };
    let border_style = if app.busy {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::Cyan)
    };
    let input = Paragraph::new(app.input.as_str())
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(title),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(input, area);

    if app.current_approval().is_none() {
        let prefix = &app.input[..app.cursor];
        let row_offset = prefix.matches('\n').count() as u16;
        let last_line = prefix.rsplit('\n').next().unwrap_or("");
        let col_offset = last_line.chars().count() as u16;
        let max_x = area.x + area.width.saturating_sub(2);
        let max_y = area.y + area.height.saturating_sub(2);
        let cx = (area.x + 1 + col_offset).min(max_x);
        let cy = (area.y + 1 + row_offset).min(max_y);
        frame.set_cursor_position((cx, cy));
    }
}

fn render_footer(frame: &mut Frame, area: Rect, app: &App) {
    let hint = if app.current_approval().is_some() {
        " [y] Allow once   [Shift+A] Allow session   [n/Esc] Deny   [Up/Down] Scroll "
    } else if app.busy {
        " [Enter] Steer   [Alt+Enter] Follow-up   [Esc/Ctrl-C] Cancel   [Shift+Tab] Mode "
    } else {
        " [Enter] Send   [Shift+Tab] Mode   [Ctrl+T] Thinking   [PgUp/PgDn] Scroll   [Ctrl-C] Quit "
    };
    frame.render_widget(
        Paragraph::new(Line::styled(hint, Style::default().fg(Color::DarkGray))),
        area,
    );
}

fn render_approval_modal(frame: &mut Frame, approval: &PendingApproval, queue_len: usize) {
    let popup = centered_rect(82, 72, frame.area());
    frame.render_widget(Clear, popup);

    let mut lines: Vec<Line<'_>> = Vec::new();
    match &approval.preview {
        ApprovalPreview::Diff { path, unified_diff } => {
            lines.push(Line::styled(
                format!("File: {path}"),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
            lines.push(Line::raw(""));
            for diff_line in unified_diff.lines() {
                let style = if diff_line.starts_with('+') && !diff_line.starts_with("+++") {
                    Style::default().fg(Color::Green)
                } else if diff_line.starts_with('-') && !diff_line.starts_with("---") {
                    Style::default().fg(Color::Red)
                } else if diff_line.starts_with("@@") {
                    Style::default().fg(Color::Cyan)
                } else {
                    Style::default()
                };
                lines.push(Line::styled(diff_line.to_owned(), style));
            }
        }
        ApprovalPreview::Command { command, workdir } => {
            if let Some(dir) = workdir {
                lines.push(Line::styled(
                    format!("Workdir: {dir}"),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            lines.push(Line::styled(
                format!("$ {command}"),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        ApprovalPreview::Generic { summary } => {
            lines.push(Line::raw(summary.clone()));
        }
    }

    let queue_suffix = if queue_len > 1 {
        format!(" (1/{queue_len})")
    } else {
        String::new()
    };
    let modal = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow))
                .title(format!(
                    " Approval required: {}{queue_suffix} — [y] once | [Shift+A] session | [n/Esc] deny ",
                    approval.tool_name
                )),
        )
        .wrap(Wrap { trim: false })
        .scroll((approval.scroll, 0));

    frame.render_widget(modal, popup);
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

fn compact_one_line(raw: &str, max_chars: usize) -> String {
    let first = raw.lines().next().unwrap_or("").trim();
    let mut chars = first.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() || raw.lines().count() > 1 {
        format!("{head}...")
    } else {
        head
    }
}
