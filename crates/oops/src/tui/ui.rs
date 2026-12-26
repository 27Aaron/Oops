use oops_proto::{ApprovalPreview, PermissionMode, TodoStatus};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use crate::interactive::{compact_one_line, sanitize_terminal_text};
use crate::tui::app::{App, PendingApproval, TranscriptItem};
use crate::tui::markdown::render_markdown_lines;

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const MAX_VISIBLE_INPUT_LINES: usize = 4;
const MAX_VISIBLE_TODO_ITEMS: usize = 6;
const MIN_HEIGHT_FOR_TODO_PANEL: u16 = 10;

pub fn render(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    let input_inner_width = area.width.saturating_sub(2).max(1) as usize;
    let input_layout = layout_input(&app.input, app.cursor, input_inner_width);
    let visible_input_lines = input_layout.lines.len().clamp(1, MAX_VISIBLE_INPUT_LINES) as u16;
    let input_box_height = visible_input_lines.saturating_add(2);

    let todo_panel_height =
        compute_todo_panel_height(area.height, input_box_height, app.todos.len());
    let mut constraints = vec![Constraint::Length(1), Constraint::Min(0)];
    if todo_panel_height > 0 {
        constraints.push(Constraint::Length(todo_panel_height));
    }
    constraints.push(Constraint::Length(input_box_height));
    constraints.push(Constraint::Length(1));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    render_status_bar(frame, chunks[0], app);
    render_transcript(frame, chunks[1], app);
    if todo_panel_height > 0 {
        render_todo_panel(frame, chunks[2], app);
        render_input(frame, chunks[3], app, &input_layout);
        render_footer(frame, chunks[4], app);
    } else {
        render_input(frame, chunks[2], app, &input_layout);
        render_footer(frame, chunks[3], app);
    }

    let queue_len = app.pending_approvals.len();
    let no_color = app.no_color;
    if let Some(approval) = app.pending_approvals.front_mut() {
        render_approval_modal(frame, approval, queue_len, no_color);
    }
}

fn compute_todo_panel_height(total_height: u16, input_box_height: u16, todo_count: usize) -> u16 {
    if todo_count == 0 || total_height < MIN_HEIGHT_FOR_TODO_PANEL {
        return 0;
    }
    let reserved = 2u16.saturating_add(input_box_height).saturating_add(3);
    let available = total_height.saturating_sub(reserved);
    if available < 3 {
        return 0;
    }
    let desired = (todo_count.min(MAX_VISIBLE_TODO_ITEMS) as u16).saturating_add(2);
    desired.min(available)
}

fn fg_style(no_color: bool, color: Color) -> Style {
    if no_color {
        Style::default()
    } else {
        Style::default().fg(color)
    }
}

fn badge_style(no_color: bool) -> Style {
    if no_color {
        Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
    } else {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    }
}

fn render_status_bar(frame: &mut Frame, area: Rect, app: &App) {
    let mode_color = match app.permission_mode {
        PermissionMode::Default => Color::Cyan,
        PermissionMode::AutoEdit => Color::Yellow,
        PermissionMode::Yolo => Color::Red,
    };
    let mut spans = vec![
        Span::styled(" oops ", badge_style(app.no_color)),
        Span::raw(format!(" {} ", sanitize_terminal_text(&app.model))),
        Span::styled(
            format!("[{}]", app.permission_mode),
            fg_style(app.no_color, mode_color).add_modifier(Modifier::BOLD),
        ),
    ];

    if let Some(id) = app.session_id.as_ref() {
        spans.push(Span::styled(
            format!("  {id}"),
            fg_style(app.no_color, Color::DarkGray),
        ));
    }

    if app.usage.input_tokens > 0 || app.usage.output_tokens > 0 {
        spans.push(Span::styled(
            format!(
                "  in:{} out:{} cache:{}",
                app.usage.input_tokens, app.usage.output_tokens, app.usage.cache_read_input_tokens
            ),
            fg_style(app.no_color, Color::DarkGray),
        ));
    }

    if !app.todos.is_empty() {
        let completed = app
            .todos
            .iter()
            .filter(|t| t.status == TodoStatus::Completed)
            .count();
        spans.push(Span::styled(
            format!("  todos:{completed}/{}", app.todos.len()),
            fg_style(app.no_color, Color::Green),
        ));
    }

    if app.busy {
        let icon = SPINNER[app.spinner_tick % SPINNER.len()];
        spans.push(Span::styled(
            format!("  {icon} running"),
            fg_style(app.no_color, Color::Yellow),
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_todo_panel(frame: &mut Frame, area: Rect, app: &App) {
    let inner_height = area.height.saturating_sub(2) as usize;
    let inner_width = area.width.saturating_sub(2) as usize;
    if inner_height == 0 || inner_width == 0 {
        return;
    }

    let completed = app
        .todos
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    let title = format!(" Todos ({completed}/{}) ", app.todos.len());
    let overflow = app.todos.len() > inner_height;
    let show_count = if overflow {
        inner_height.saturating_sub(1)
    } else {
        app.todos.len().min(inner_height)
    };

    let mut lines = Vec::with_capacity(inner_height);
    let content_budget = inner_width.saturating_sub(5);
    for item in app.todos.iter().take(show_count) {
        let (icon_style, text_style) = match item.status {
            TodoStatus::Completed => (
                fg_style(app.no_color, Color::Green),
                fg_style(app.no_color, Color::DarkGray),
            ),
            TodoStatus::InProgress => (
                fg_style(app.no_color, Color::Yellow).add_modifier(Modifier::BOLD),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            TodoStatus::Pending => (Style::default(), Style::default()),
            TodoStatus::Cancelled => (
                fg_style(app.no_color, Color::DarkGray),
                fg_style(app.no_color, Color::DarkGray),
            ),
        };
        let label = compact_one_line(&item.content, content_budget);
        lines.push(Line::from(vec![
            Span::styled(format!("{} ", item.status.icon()), icon_style),
            Span::styled(label, text_style),
        ]));
    }
    if overflow {
        let remaining = app.todos.len().saturating_sub(show_count);
        lines.push(Line::styled(
            format!("... (+{remaining} more)"),
            fg_style(app.no_color, Color::DarkGray),
        ));
    }

    let widget = Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(title));
    frame.render_widget(widget, area);
}

fn render_transcript(frame: &mut Frame, area: Rect, app: &mut App) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let inner_height = area.height.saturating_sub(2) as usize;
    let inner_width = area.width.saturating_sub(2) as usize;
    if inner_width == 0 || inner_height == 0 {
        app.scroll_from_bottom = 0;
        let widget =
            Paragraph::new(Vec::<Line<'_>>::new()).block(Block::default().borders(Borders::ALL));
        frame.render_widget(widget, area);
        return;
    }

    if app.transcript.is_empty() {
        let intro = wrap_lines_to_width(
            vec![
                Line::styled(
                    format!(
                        "Workspace: {}",
                        sanitize_terminal_text(&app.workspace_display)
                    ),
                    fg_style(app.no_color, Color::DarkGray),
                ),
                Line::styled(
                    "Type a prompt and press Enter to begin.",
                    fg_style(app.no_color, Color::DarkGray),
                ),
            ],
            inner_width,
        );
        app.scroll_from_bottom = 0;
        let visible_end = intro.len().min(inner_height);
        let widget = Paragraph::new(intro[..visible_end].to_vec())
            .block(Block::default().borders(Borders::ALL));
        frame.render_widget(widget, area);
        return;
    }

    let no_color = app.no_color;
    let show_thinking = app.show_thinking;
    if app.render_cache.width != inner_width
        || app.render_cache.no_color != no_color
        || app.render_cache.show_thinking != show_thinking
    {
        app.render_cache.width = inner_width;
        app.render_cache.no_color = no_color;
        app.render_cache.show_thinking = show_thinking;
        app.render_cache.entries.clear();
    }
    app.render_cache.entries.resize(app.transcript.len(), None);

    let mut total_rows = 0usize;
    for (idx, item) in app.transcript.iter().enumerate() {
        let entry = app.render_cache.entries[idx].get_or_insert_with(|| {
            wrap_lines_to_width(
                render_item_lines(item, no_color, show_thinking),
                inner_width,
            )
        });
        total_rows = total_rows.saturating_add(entry.len());
    }

    let max_scroll = total_rows.saturating_sub(inner_height);
    let max_scroll_u16 = max_scroll.min(u16::MAX as usize) as u16;
    app.scroll_from_bottom = app.scroll_from_bottom.min(max_scroll_u16);
    let scroll_top = max_scroll.saturating_sub(app.scroll_from_bottom as usize);
    let visible_end = scroll_top.saturating_add(inner_height).min(total_rows);

    let mut visible_lines: Vec<Line<'static>> =
        Vec::with_capacity(visible_end.saturating_sub(scroll_top));
    if scroll_top < total_rows {
        let mut cursor_row = 0usize;
        for cached in app.render_cache.entries.iter().flatten() {
            let next_row = cursor_row + cached.len();
            if next_row > scroll_top && cursor_row < visible_end {
                let slice_start = scroll_top.saturating_sub(cursor_row);
                let slice_end = visible_end.saturating_sub(cursor_row).min(cached.len());
                visible_lines.extend_from_slice(&cached[slice_start..slice_end]);
            }
            cursor_row = next_row;
            if cursor_row >= visible_end {
                break;
            }
        }
    }

    let widget = Paragraph::new(visible_lines).block(Block::default().borders(Borders::ALL));
    frame.render_widget(widget, area);
}

fn render_item_lines(
    item: &TranscriptItem,
    no_color: bool,
    show_thinking: bool,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    match item {
        TranscriptItem::User(text) => {
            let clean = sanitize_terminal_text(text);
            for (i, line) in clean.lines().enumerate() {
                let prefix = if i == 0 { "you> " } else { "     " };
                lines.push(Line::from(vec![
                    Span::styled(
                        prefix,
                        fg_style(no_color, Color::Cyan).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(line.to_owned()),
                ]));
            }
            lines.push(Line::raw(""));
        }
        TranscriptItem::Assistant { text, thinking } => {
            if show_thinking && !thinking.is_empty() {
                let clean_thinking = sanitize_terminal_text(thinking);
                for line in clean_thinking.lines() {
                    lines.push(Line::styled(
                        format!("  {line}"),
                        fg_style(no_color, Color::DarkGray).add_modifier(Modifier::ITALIC),
                    ));
                }
            }
            let clean_text = sanitize_terminal_text(text);
            lines.extend(render_markdown_lines(&clean_text, no_color));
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
            let clean_name = sanitize_terminal_text(name);
            let clean_input = sanitize_terminal_text(input_json);
            lines.push(Line::from(vec![
                Span::styled(
                    format!("[tool:{badge}] "),
                    fg_style(no_color, color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(clean_name, Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(
                    format!(" {}", compact_one_line(&clean_input, 80)),
                    fg_style(no_color, Color::DarkGray),
                ),
            ]));
            if let Some(out) = output {
                let clean_out = sanitize_terminal_text(out);
                for preview_line in clean_out.lines().take(6) {
                    lines.push(Line::styled(
                        format!("  {preview_line}"),
                        fg_style(
                            no_color,
                            if *is_error {
                                Color::Red
                            } else {
                                Color::DarkGray
                            },
                        ),
                    ));
                }
                if clean_out.lines().nth(6).is_some() {
                    lines.push(Line::styled("  ...", fg_style(no_color, Color::DarkGray)));
                }
            }
        }
        TranscriptItem::Notice { text, is_error } => {
            let style = fg_style(no_color, if *is_error { Color::Red } else { Color::Yellow });
            let clean = sanitize_terminal_text(text);
            for line in clean.lines() {
                lines.push(Line::styled(format!("[{line}]"), style));
            }
        }
    }
    lines
}

fn char_display_width(c: char) -> usize {
    let mut buf = [0u8; 4];
    Span::raw(&*c.encode_utf8(&mut buf)).width()
}

/// 按终端显示宽度词级折行，使滚动行数与实际渲染行数一致。
fn wrap_lines_to_width(lines: Vec<Line<'_>>, max_width: usize) -> Vec<Line<'static>> {
    if max_width == 0 {
        return Vec::new();
    }
    let mut wrapped = Vec::with_capacity(lines.len());
    for line in lines {
        wrap_single_line(line, max_width, &mut wrapped);
    }
    wrapped
}

fn wrap_single_line(line: Line<'_>, max_width: usize, out: &mut Vec<Line<'static>>) {
    let base_style = line.style;
    let start_len = out.len();
    let mut cur_spans: Vec<(String, Style)> = Vec::new();
    let mut cur_width = 0usize;
    let mut word: Vec<(char, Style, usize)> = Vec::new();
    let mut word_width = 0usize;

    let push_styled_char = |spans: &mut Vec<(String, Style)>, ch: char, style: Style| {
        if let Some((text, prev_style)) = spans.last_mut()
            && *prev_style == style
        {
            text.push(ch);
            return;
        }
        spans.push((ch.to_string(), style));
    };

    let flush_cur =
        |out: &mut Vec<Line<'static>>, spans: &mut Vec<(String, Style)>, width: &mut usize| {
            let built: Vec<Span<'static>> = spans
                .drain(..)
                .map(|(text, style)| Span::styled(text, style))
                .collect();
            out.push(Line::from(built));
            *width = 0;
        };

    let flush_word = |out: &mut Vec<Line<'static>>,
                      cur_spans: &mut Vec<(String, Style)>,
                      cur_width: &mut usize,
                      word: &mut Vec<(char, Style, usize)>,
                      word_width: &mut usize| {
        if word.is_empty() {
            return;
        }
        if *cur_width > 0 && cur_width.saturating_add(*word_width) > max_width {
            flush_cur(out, cur_spans, cur_width);
        }
        for (ch, style, w) in word.drain(..) {
            if *cur_width > 0 && cur_width.saturating_add(w) > max_width {
                flush_cur(out, cur_spans, cur_width);
            }
            push_styled_char(cur_spans, ch, style);
            *cur_width = cur_width.saturating_add(w);
        }
        *word_width = 0;
    };

    for span in line.spans {
        let style = base_style.patch(span.style);
        for ch in span.content.chars() {
            let w = char_display_width(ch);
            if ch.is_whitespace() {
                flush_word(
                    out,
                    &mut cur_spans,
                    &mut cur_width,
                    &mut word,
                    &mut word_width,
                );
                if cur_width.saturating_add(w) <= max_width {
                    push_styled_char(&mut cur_spans, ch, style);
                    cur_width = cur_width.saturating_add(w);
                } else if cur_width > 0 {
                    flush_cur(out, &mut cur_spans, &mut cur_width);
                } else {
                    push_styled_char(&mut cur_spans, ch, style);
                    cur_width = cur_width.saturating_add(w);
                }
            } else {
                word.push((ch, style, w));
                word_width = word_width.saturating_add(w);
            }
        }
    }

    flush_word(
        out,
        &mut cur_spans,
        &mut cur_width,
        &mut word,
        &mut word_width,
    );

    if !cur_spans.is_empty() || out.len() == start_len {
        flush_cur(out, &mut cur_spans, &mut cur_width);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InputLayout {
    lines: Vec<String>,
    cursor_row: usize,
    cursor_col: usize,
}

/// 按终端显示宽度折行输入文本并定位光标，兼容 CJK 宽字符与末尾换行。
fn layout_input(input: &str, cursor: usize, inner_width: usize) -> InputLayout {
    let max_width = inner_width.max(1);
    let clamped_cursor = cursor.min(input.len());
    let mut lines = vec![String::new()];
    let mut cur_col = 0usize;
    let mut cursor_row = 0usize;
    let mut cursor_col = 0usize;
    let mut cursor_recorded = false;

    for (byte_idx, ch) in input.char_indices() {
        if ch == '\n' {
            if !cursor_recorded && byte_idx >= clamped_cursor {
                cursor_row = lines.len().saturating_sub(1);
                cursor_col = cur_col;
                cursor_recorded = true;
            }
            lines.push(String::new());
            cur_col = 0;
            continue;
        }
        if ch == '\r' {
            if !cursor_recorded && byte_idx >= clamped_cursor {
                cursor_row = lines.len().saturating_sub(1);
                cursor_col = cur_col;
                cursor_recorded = true;
            }
            continue;
        }

        let display_str = if ch == '\t' {
            "    ".to_owned()
        } else if ch.is_control() {
            String::new()
        } else {
            ch.to_string()
        };
        let w = if ch == '\t' {
            4
        } else if ch.is_control() {
            0
        } else {
            char_display_width(ch)
        };

        if cur_col > 0 && cur_col.saturating_add(w) > max_width {
            lines.push(String::new());
            cur_col = 0;
        }
        if !cursor_recorded && byte_idx >= clamped_cursor {
            cursor_row = lines.len().saturating_sub(1);
            cursor_col = cur_col;
            cursor_recorded = true;
        }
        if let Some(last) = lines.last_mut() {
            last.push_str(&display_str);
        }
        cur_col = cur_col.saturating_add(w);
    }

    if !cursor_recorded {
        cursor_row = lines.len().saturating_sub(1);
        cursor_col = cur_col;
    }

    InputLayout {
        lines,
        cursor_row,
        cursor_col,
    }
}

fn render_input(frame: &mut Frame, area: Rect, app: &App, layout: &InputLayout) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let title = if app.busy {
        " Input (running: Enter=steer, Alt+Enter=follow-up) "
    } else {
        " Input "
    };
    let border_style = fg_style(
        app.no_color,
        if app.busy { Color::Yellow } else { Color::Cyan },
    );

    let visible_height = area.height.saturating_sub(2) as usize;
    let scroll_y = if visible_height == 0 {
        0
    } else {
        layout
            .cursor_row
            .saturating_add(1)
            .saturating_sub(visible_height)
    };
    let rendered_lines: Vec<Line<'_>> =
        layout.lines.iter().map(|l| Line::raw(l.as_str())).collect();
    let input = Paragraph::new(rendered_lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(title),
        )
        .scroll((scroll_y.min(u16::MAX as usize) as u16, 0));
    frame.render_widget(input, area);

    if app.current_approval().is_none() && area.width >= 3 && area.height >= 3 {
        let max_x = area.x.saturating_add(area.width.saturating_sub(2));
        let max_y = area.y.saturating_add(area.height.saturating_sub(2));
        let rel_row = layout
            .cursor_row
            .saturating_sub(scroll_y)
            .min(u16::MAX as usize) as u16;
        let rel_col = layout.cursor_col.min(u16::MAX as usize) as u16;
        let cx = area.x.saturating_add(1).saturating_add(rel_col).min(max_x);
        let cy = area.y.saturating_add(1).saturating_add(rel_row).min(max_y);
        frame.set_cursor_position((cx, cy));
    }
}

fn render_footer(frame: &mut Frame, area: Rect, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let hint = if app.current_approval().is_some() {
        " [y] Allow once   [Shift+A] Allow session   [n/Esc] Deny   [Up/Down] Scroll "
    } else if app.busy {
        " [Enter] Steer   [Alt+Enter] Follow-up   [Esc/Ctrl-C] Cancel   [Shift+Tab] Mode "
    } else {
        " [Enter] Send   [Shift+Tab] Mode   [Ctrl+T] Thinking   [PgUp/PgDn] Scroll   [Ctrl-C] Quit "
    };
    frame.render_widget(
        Paragraph::new(Line::styled(hint, fg_style(app.no_color, Color::DarkGray))),
        area,
    );
}

fn render_approval_modal(
    frame: &mut Frame,
    approval: &mut PendingApproval,
    queue_len: usize,
    no_color: bool,
) {
    let popup = centered_rect(82, 72, frame.area());
    if popup.width < 3 || popup.height < 3 {
        return;
    }
    frame.render_widget(Clear, popup);

    let mut lines: Vec<Line<'_>> = Vec::new();
    match &approval.preview {
        ApprovalPreview::Diff { path, unified_diff } => {
            lines.push(Line::styled(
                format!("File: {}", sanitize_terminal_text(path)),
                fg_style(no_color, Color::Cyan).add_modifier(Modifier::BOLD),
            ));
            lines.push(Line::raw(""));
            let clean_diff = sanitize_terminal_text(unified_diff);
            for diff_line in clean_diff.lines() {
                let style = if diff_line.starts_with('+') && !diff_line.starts_with("+++") {
                    fg_style(no_color, Color::Green)
                } else if diff_line.starts_with('-') && !diff_line.starts_with("---") {
                    fg_style(no_color, Color::Red)
                } else if diff_line.starts_with("@@") {
                    fg_style(no_color, Color::Cyan)
                } else {
                    Style::default()
                };
                lines.push(Line::styled(diff_line.to_owned(), style));
            }
        }
        ApprovalPreview::Command { command, workdir } => {
            if let Some(dir) = workdir {
                lines.push(Line::styled(
                    format!("Workdir: {}", sanitize_terminal_text(dir)),
                    fg_style(no_color, Color::DarkGray),
                ));
            }
            lines.push(Line::styled(
                format!("$ {}", sanitize_terminal_text(command)),
                fg_style(no_color, Color::Yellow).add_modifier(Modifier::BOLD),
            ));
        }
        ApprovalPreview::Generic { summary } => {
            let clean = sanitize_terminal_text(summary);
            for line in clean.lines() {
                lines.push(Line::raw(line.to_owned()));
            }
        }
    }

    let inner_height = popup.height.saturating_sub(2) as usize;
    let inner_width = popup.width.saturating_sub(2) as usize;
    let wrapped = wrap_lines_to_width(lines, inner_width);
    let total_rows = wrapped.len();
    let max_scroll = total_rows
        .saturating_sub(inner_height)
        .min(u16::MAX as usize) as u16;
    approval.scroll = approval.scroll.min(max_scroll);
    let scroll_top = approval.scroll as usize;
    let visible_end = scroll_top.saturating_add(inner_height).min(total_rows);
    let visible_lines: Vec<Line<'_>> = if inner_height == 0 || scroll_top >= total_rows {
        Vec::new()
    } else {
        wrapped[scroll_top..visible_end].to_vec()
    };

    let queue_suffix = if queue_len > 1 {
        format!(" (1/{queue_len})")
    } else {
        String::new()
    };
    let modal = Paragraph::new(visible_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(fg_style(no_color, Color::Yellow))
            .title(format!(
                " Approval required: {}{queue_suffix} — [y] once | [Shift+A] session | [n/Esc] deny ",
                sanitize_terminal_text(&approval.tool_name)
            )),
    );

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

#[cfg(test)]
mod tests {
    use oops_proto::{Event, ToolCallId};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;

    #[test]
    fn strips_ansi_csi_osc_and_control_chars() {
        let dirty = "\x1b[31;1mERR\x1b[0m\r\n\x1b]0;title\x07ok\x1b]8;;https://ex\x1b\\link\x1b]8;;\x1b\\\rbad\x07\t!";
        let clean = sanitize_terminal_text(dirty);
        assert_eq!(clean, "ERR\noklinkbad    !");
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains('\r'));
    }

    #[test]
    fn computes_cjk_cursor_trailing_newline_and_soft_wrap() {
        let layout = layout_input("你好a", "你好".len(), 10);
        assert_eq!(layout.lines, vec!["你好a"]);
        assert_eq!(layout.cursor_row, 0);
        assert_eq!(layout.cursor_col, 4);

        let trailing = layout_input("abc\n", 4, 10);
        assert_eq!(trailing.lines, vec!["abc", ""]);
        assert_eq!(trailing.cursor_row, 1);
        assert_eq!(trailing.cursor_col, 0);

        // 宽度 5 仅容下 2 个宽字符（宽 4），第 3 个折到下一行。
        let wrapped = layout_input("中文测试", "中文测试".len(), 5);
        assert_eq!(wrapped.lines, vec!["中文", "测试"]);
        assert_eq!(wrapped.cursor_row, 1);
        assert_eq!(wrapped.cursor_col, 4);

        let on_wrapped_char = layout_input("中文测试", "中文".len(), 5);
        assert_eq!(on_wrapped_char.cursor_row, 1);
        assert_eq!(on_wrapped_char.cursor_col, 0);
    }

    #[test]
    fn renders_safely_on_tiny_terminals_without_panic() {
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        app.input = "你好\n世界\n第三行\n第四行\n第五行".into();
        app.cursor = app.input.len();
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
    }

    #[test]
    fn clamps_scroll_and_handles_huge_transcript_without_u16_overflow() {
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        app.scroll_from_bottom = 9999;

        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        assert_eq!(app.scroll_from_bottom, 0);

        // 超过 u16::MAX 行时不得溢出 panic，且底部内容仍可见。
        let mut huge = "a\n".repeat(70_000);
        huge.push_str("BOTTOM_MARKER");
        app.transcript.push(TranscriptItem::Assistant {
            text: huge,
            thinking: String::new(),
        });
        app.scroll_from_bottom = 0;
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("BOTTOM_MARKER"));

        app.scroll_from_bottom = 500;
        terminal.draw(|f| render(f, &mut app)).unwrap();
        assert_eq!(app.scroll_from_bottom, 500);
    }

    #[test]
    fn rendered_transcript_contains_no_raw_ansi_escape() {
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        app.apply_event(Event::ToolExecutionCompleted {
            id: ToolCallId::parse("c1").unwrap(),
            name: "bash".into(),
            output: "\x1b[32mgreen ok\x1b[0m\roverwrite".into(),
            is_error: false,
        });

        let mut terminal = Terminal::new(TestBackend::new(60, 14)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();

        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("green okoverwrite"));
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\r'));
    }

    #[test]
    fn no_color_follows_spec_and_renders_monochrome_cells() {
        use std::ffi::OsStr;

        use crate::tui::app::no_color_from_env_val;

        assert!(!no_color_from_env_val(None));
        assert!(!no_color_from_env_val(Some(OsStr::new(""))));
        assert!(no_color_from_env_val(Some(OsStr::new("1"))));
        assert!(no_color_from_env_val(Some(OsStr::new("false"))));

        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Yolo, &[]);
        app.no_color = true;
        app.busy = true;
        app.show_thinking = true;
        app.usage.input_tokens = 12;
        app.transcript.push(TranscriptItem::User("hello".into()));
        app.transcript.push(TranscriptItem::Assistant {
            text: "answer".into(),
            thinking: "thought".into(),
        });
        app.transcript.push(TranscriptItem::Tool {
            id: ToolCallId::parse("c1").unwrap(),
            name: "edit".into(),
            input_json: r#"{"path":"a.rs"}"#.into(),
            output: Some("failed".into()),
            is_error: true,
        });
        app.transcript.push(TranscriptItem::Notice {
            text: "warn".into(),
            is_error: false,
        });
        app.apply_event(Event::ApprovalRequired {
            tool_use_id: ToolCallId::parse("c2").unwrap(),
            tool_name: "edit".into(),
            preview: ApprovalPreview::Diff {
                path: "a.rs".into(),
                unified_diff: "--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new".into(),
            },
        });

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();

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
}
