use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::interactive::sanitize_terminal_text;
use crate::tui::app::{App, ToolRunState, TranscriptItem};
use crate::tui::editor::char_display_width;
use crate::tui::markdown::render_markdown_lines;
use crate::tui::theme::Theme;
use crate::tui::tool_format::{format_tool_header, is_unified_diff, summarize_tool_output};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const MAX_COLLAPSED_ERROR_LINES: usize = 4;
const MAX_EXPANDED_TOOL_LINES: usize = 40;

pub(crate) fn render_transcript(
    frame: &mut Frame,
    area: Rect,
    app: &mut App,
    now: Instant,
    theme: Theme,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let left_pad: usize = if area.width >= 24 {
        2
    } else if area.width >= 8 {
        1
    } else {
        0
    };
    let has_scrollbar_col = area.width >= 10;
    let right_reserve = usize::from(has_scrollbar_col) + usize::from(area.width >= 16);
    let content_width = (area.width as usize)
        .saturating_sub(left_pad + right_reserve)
        .max(1);
    let inner_height = area.height as usize;

    if app.transcript.is_empty() && !app.busy {
        app.scroll_from_bottom = 0;
        app.last_rendered_rows = 0;
        app.unseen_output = false;
        render_welcome(frame, area, app, left_pad, content_width, theme);
        return;
    }

    let no_color = app.no_color;
    let show_thinking = app.show_thinking;
    let expand_tools = app.expand_tools;
    if app.render_cache.width != content_width
        || app.render_cache.no_color != no_color
        || app.render_cache.show_thinking != show_thinking
        || app.render_cache.expand_tools != expand_tools
    {
        app.render_cache.width = content_width;
        app.render_cache.no_color = no_color;
        app.render_cache.show_thinking = show_thinking;
        app.render_cache.expand_tools = expand_tools;
        app.render_cache.entries.clear();
    }
    app.render_cache.entries.resize(app.transcript.len(), None);

    let mut total_rows = 0usize;
    for (idx, item) in app.transcript.iter().enumerate() {
        let entry = app.render_cache.entries[idx].get_or_insert_with(|| {
            wrap_lines_to_width(
                render_item_lines(item, no_color, show_thinking, expand_tools),
                content_width,
            )
        });
        total_rows = total_rows.saturating_add(entry.len());
    }

    let activity_line = if app.busy {
        let icon = SPINNER[app.spinner_tick % SPINNER.len()];
        let elapsed = app
            .turn_started_at
            .map(|start| {
                let secs = now.saturating_duration_since(start).as_secs_f32();
                format!(" ({secs:.1}s)")
            })
            .unwrap_or_default();
        Some(Line::from(vec![
            Span::styled(format!("{icon} "), theme.tool_running()),
            Span::styled(format!("{}…", app.activity.label()), theme.muted()),
            Span::styled(elapsed, theme.muted()),
        ]))
    } else {
        None
    };

    let activity_rows = usize::from(activity_line.is_some());
    total_rows = total_rows.saturating_add(activity_rows);

    // 向上翻阅历史期间，若底部新增流式输出则同步上移偏移量，锁住当前阅读视口不跳动。
    if app.scroll_from_bottom > 0 && total_rows > app.last_rendered_rows {
        let growth = total_rows - app.last_rendered_rows;
        app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(growth);
        app.unseen_output = true;
    }
    app.last_rendered_rows = total_rows;

    let max_scroll = total_rows.saturating_sub(inner_height);
    app.scroll_from_bottom = app.scroll_from_bottom.min(max_scroll);
    if app.scroll_from_bottom == 0 {
        app.unseen_output = false;
    }

    let scroll_top = max_scroll.saturating_sub(app.scroll_from_bottom);
    let visible_end = scroll_top.saturating_add(inner_height).min(total_rows);
    let prefix_pad = " ".repeat(left_pad);

    let mut visible_lines: Vec<Line<'static>> =
        Vec::with_capacity(visible_end.saturating_sub(scroll_top));
    if scroll_top < total_rows {
        let mut cursor_row = 0usize;
        for cached in app.render_cache.entries.iter().flatten() {
            let next_row = cursor_row + cached.len();
            if next_row > scroll_top && cursor_row < visible_end {
                let slice_start = scroll_top.saturating_sub(cursor_row);
                let slice_end = visible_end.saturating_sub(cursor_row).min(cached.len());
                for line in &cached[slice_start..slice_end] {
                    visible_lines.push(indent_line(line, &prefix_pad));
                }
            }
            cursor_row = next_row;
            if cursor_row >= visible_end {
                break;
            }
        }
        if let Some(act_line) = activity_line
            && cursor_row >= scroll_top
            && cursor_row < visible_end
        {
            visible_lines.push(indent_line(&act_line, &prefix_pad));
        }
    }

    let text_area = if has_scrollbar_col && max_scroll > 0 {
        Rect::new(area.x, area.y, area.width.saturating_sub(1), area.height)
    } else {
        area
    };
    frame.render_widget(Paragraph::new(visible_lines), text_area);

    if has_scrollbar_col && max_scroll > 0 {
        let sb_area = Rect::new(
            area.x.saturating_add(area.width.saturating_sub(1)),
            area.y,
            1,
            area.height,
        );
        render_scrollbar(frame, sb_area, total_rows, inner_height, scroll_top, theme);
    }
}

fn render_scrollbar(
    frame: &mut Frame,
    area: Rect,
    total_rows: usize,
    viewport_rows: usize,
    scroll_top: usize,
    theme: Theme,
) {
    let track_h = area.height as usize;
    if track_h == 0 || total_rows <= viewport_rows {
        return;
    }
    let thumb_h = ((viewport_rows.saturating_mul(track_h)) / total_rows)
        .max(1)
        .min(track_h);
    let max_scroll = total_rows.saturating_sub(viewport_rows).max(1);
    let max_thumb_top = track_h.saturating_sub(thumb_h);
    let thumb_top = (scroll_top.saturating_mul(max_thumb_top)) / max_scroll;
    let thumb_end = thumb_top.saturating_add(thumb_h);

    let mut lines = Vec::with_capacity(track_h);
    for row in 0..track_h {
        if row >= thumb_top && row < thumb_end {
            lines.push(Line::styled("┃", theme.muted()));
        } else {
            lines.push(Line::raw(" "));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_welcome(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    left_pad: usize,
    content_width: usize,
    theme: Theme,
) {
    let clean_ws = sanitize_terminal_text(&app.workspace_display);
    let clean_model = sanitize_terminal_text(&app.model);
    let raw_lines = vec![
        Line::raw(""),
        Line::from(vec![
            Span::styled("● oops", theme.brand()),
            Span::styled("  terminal coding agent", theme.muted()),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::styled("Workspace  ", theme.muted()),
            Span::raw(clean_ws),
        ]),
        Line::from(vec![
            Span::styled("Model      ", theme.muted()),
            Span::raw(clean_model),
            Span::styled("  ·  ", theme.muted()),
            Span::styled(
                app.permission_mode.to_string(),
                theme.mode_style(app.permission_mode),
            ),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::styled("• ", theme.accent()),
            Span::styled("Type a prompt and press ", theme.muted()),
            Span::styled("Enter", theme.key_hint()),
            Span::styled(" to start", theme.muted()),
        ]),
        Line::from(vec![
            Span::styled("• ", theme.accent()),
            Span::styled("Type ", theme.muted()),
            Span::styled("/", theme.key_hint()),
            Span::styled(" for commands (", theme.muted()),
            Span::styled("/help", theme.accent()),
            Span::styled(", ", theme.muted()),
            Span::styled("/tree", theme.accent()),
            Span::styled(", ", theme.muted()),
            Span::styled("/compact", theme.accent()),
            Span::styled(", ", theme.muted()),
            Span::styled("/mode", theme.accent()),
            Span::styled(")", theme.muted()),
        ]),
        Line::from(vec![
            Span::styled("• ", theme.accent()),
            Span::styled("Shift+Tab", theme.key_hint()),
            Span::styled(" mode · ", theme.muted()),
            Span::styled("Ctrl+O", theme.key_hint()),
            Span::styled(" tool output · ", theme.muted()),
            Span::styled("Ctrl+T", theme.key_hint()),
            Span::styled(" thinking", theme.muted()),
        ]),
    ];

    let wrapped = wrap_lines_to_width(raw_lines, content_width);
    let pad = " ".repeat(left_pad);
    let visible: Vec<Line<'static>> = wrapped
        .into_iter()
        .take(area.height as usize)
        .map(|line| indent_line(&line, &pad))
        .collect();
    frame.render_widget(Paragraph::new(visible), area);
}

fn indent_line(line: &Line<'static>, prefix: &str) -> Line<'static> {
    if prefix.is_empty() {
        return line.clone();
    }
    let mut spans = Vec::with_capacity(line.spans.len() + 1);
    spans.push(Span::raw(prefix.to_owned()));
    spans.extend(line.spans.iter().cloned());
    Line::from(spans).style(line.style)
}

fn render_item_lines(
    item: &TranscriptItem,
    no_color: bool,
    show_thinking: bool,
    expand_tools: bool,
) -> Vec<Line<'static>> {
    let theme = Theme::new(no_color);
    let mut lines: Vec<Line<'static>> = Vec::new();
    match item {
        TranscriptItem::User(text) => {
            let clean = sanitize_terminal_text(text);
            for line in clean.lines() {
                lines.push(Line::from(vec![
                    Span::styled("┃ ", theme.user_gutter()),
                    Span::styled(line.to_owned(), theme.user_text()),
                ]));
            }
            lines.push(Line::raw(""));
        }
        TranscriptItem::Steer(text) => {
            let clean = sanitize_terminal_text(text);
            for (i, line) in clean.lines().enumerate() {
                let prefix = if i == 0 { "↪ steer  " } else { "         " };
                lines.push(Line::from(vec![
                    Span::styled(prefix, theme.steer_gutter()),
                    Span::raw(line.to_owned()),
                ]));
            }
            lines.push(Line::raw(""));
        }
        TranscriptItem::Assistant { text, thinking } => {
            if !thinking.is_empty() {
                let clean_thinking = sanitize_terminal_text(thinking);
                let line_count = clean_thinking.lines().count().max(1);
                let unit = if line_count == 1 { "line" } else { "lines" };
                if show_thinking {
                    lines.push(Line::styled(
                        format!("▾ Thinking ({line_count} {unit}) · Ctrl+T"),
                        theme.thinking_header(),
                    ));
                    for line in clean_thinking.lines() {
                        lines.push(Line::from(vec![
                            Span::styled("│ ", theme.muted()),
                            Span::styled(line.to_owned(), theme.thinking_body()),
                        ]));
                    }
                } else {
                    lines.push(Line::styled(
                        format!("▸ Thinking ({line_count} {unit}) · Ctrl+T"),
                        theme.thinking_header(),
                    ));
                }
            }
            if !text.is_empty() {
                let clean_text = sanitize_terminal_text(text);
                lines.extend(render_markdown_lines(&clean_text, no_color));
            }
            lines.push(Line::raw(""));
        }
        TranscriptItem::Tool {
            name,
            input_json,
            output,
            state,
            ..
        } => {
            let (verb, detail) = format_tool_header(name, input_json);
            let (icon, icon_style) = match state {
                ToolRunState::Preparing => ("◌ ", theme.tool_running()),
                ToolRunState::Running => ("● ", theme.tool_running()),
                ToolRunState::Done => ("✓ ", theme.tool_ok()),
                ToolRunState::Error => ("✗ ", theme.tool_err()),
            };

            let mut header_spans = vec![
                Span::styled(icon, icon_style),
                Span::styled(verb, theme.tool_verb()),
            ];
            if !detail.is_empty() {
                header_spans.push(Span::raw(format!(" {detail}")));
            }
            match state {
                ToolRunState::Preparing => {
                    header_spans.push(Span::styled(" · preparing…", theme.tool_meta()));
                }
                ToolRunState::Running => {
                    header_spans.push(Span::styled(" · running…", theme.tool_meta()));
                }
                ToolRunState::Done => {
                    if let Some(out) = output {
                        let summary = summarize_tool_output(out, false);
                        header_spans.push(Span::styled(format!(" · {summary}"), theme.tool_meta()));
                    }
                }
                ToolRunState::Error => {
                    header_spans.push(Span::styled(" · failed", theme.tool_err()));
                }
            }
            lines.push(Line::from(header_spans));

            let is_err = *state == ToolRunState::Error;
            if let Some(out) = output
                && (expand_tools || is_err)
            {
                let clean_out = sanitize_terminal_text(out);
                let max_lines = if expand_tools {
                    MAX_EXPANDED_TOOL_LINES
                } else {
                    MAX_COLLAPSED_ERROR_LINES
                };
                let diff_mode = !is_err && is_unified_diff(&clean_out);
                let all_lines: Vec<&str> = clean_out.lines().collect();
                for (i, preview_line) in all_lines.iter().take(max_lines).enumerate() {
                    let gutter = if i == 0 { "  ⎿ " } else { "    " };
                    let line_style = if is_err {
                        theme.tool_output_err()
                    } else if diff_mode {
                        if preview_line.starts_with('+') && !preview_line.starts_with("+++") {
                            theme.diff_add()
                        } else if preview_line.starts_with('-') && !preview_line.starts_with("---")
                        {
                            theme.diff_del()
                        } else if preview_line.starts_with("@@") {
                            theme.diff_hunk()
                        } else {
                            theme.tool_output()
                        }
                    } else {
                        theme.tool_output()
                    };
                    lines.push(Line::from(vec![
                        Span::styled(gutter, theme.muted()),
                        Span::styled((*preview_line).to_owned(), line_style),
                    ]));
                }
                if all_lines.len() > max_lines {
                    let remaining = all_lines.len() - max_lines;
                    lines.push(Line::styled(
                        format!("    … (+{remaining} more lines)"),
                        theme.muted(),
                    ));
                }
                lines.push(Line::raw(""));
            }
        }
        TranscriptItem::Notice { text, is_error } => {
            let style = theme.notice(*is_error);
            let icon = if *is_error { "✕ " } else { "△ " };
            let clean = sanitize_terminal_text(text);
            for (i, line) in clean.lines().enumerate() {
                let prefix = if i == 0 { icon } else { "  " };
                lines.push(Line::styled(format!("{prefix}{line}"), style));
            }
        }
    }
    lines
}

/// 按终端显示宽度词级折行，使滚动行数与实际渲染行数一致。
pub(crate) fn wrap_lines_to_width(lines: Vec<Line<'_>>, max_width: usize) -> Vec<Line<'static>> {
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
