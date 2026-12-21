use std::borrow::Cow;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::tui::app::{AppState, ToolStatus, TranscriptItem};
use crate::tui::markdown::render_markdown_lines;
use crate::tui::modals;

const MAX_EXPANDED_TOOL_OUTPUT_LINES: usize = 40;
const MAX_RUNNING_TOOL_TAIL_LINES: usize = 8;
const MAX_COMPOSER_VISIBLE_LINES: usize = 4;

pub(super) fn render(frame: &mut Frame, app: &mut AppState) {
    let area = frame.area();
    if area.width < 10 || area.height < 6 {
        let msg = Paragraph::new("Terminal too small for Oops TUI");
        frame.render_widget(msg, area);
        return;
    }

    let composer_inner_w = area.width.saturating_sub(2).max(1) as usize;
    let composer_layout = layout_composer(
        app.composer.text(),
        app.composer.cursor_byte(),
        composer_inner_w,
    );
    let composer_lines = composer_layout
        .lines
        .len()
        .clamp(1, MAX_COMPOSER_VISIBLE_LINES) as u16;
    let show_queue = !app.queued_prompts.is_empty() && area.height >= 8;
    let queue_height = u16::from(show_queue);
    let composer_height =
        (composer_lines + 2).min(area.height.saturating_sub(4 + queue_height).max(3));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(queue_height),
            Constraint::Length(composer_height),
            Constraint::Length(1),
        ])
        .split(area);

    render_status_bar(frame, chunks[0], app);
    if show_queue {
        render_queue_banner(frame, chunks[2], app);
    }
    render_composer(frame, chunks[3], app, &composer_layout);
    render_footer(frame, chunks[4], app);
    render_transcript(frame, chunks[1], app);

    if let Some(modal) = app.help_modal.as_mut() {
        modals::render_help_modal(frame, area, modal);
    } else if let Some(modal) = app.copy_modal.as_ref() {
        modals::render_copy_modal(frame, area, modal);
    } else if let Some(modal) = app.approval_modal.as_mut() {
        modals::render_approval_modal(frame, area, modal);
    } else if let Some(modal) = app.sessions_modal.as_ref() {
        modals::render_sessions_modal(frame, area, modal, app.session_id.as_ref());
    } else if let Some(popup) = app.completion_popup.as_ref() {
        modals::render_completion_popup(frame, chunks[3], popup);
    }
}

fn render_status_bar(frame: &mut Frame, area: Rect, app: &AppState) {
    let (state_label, state_color) = if app.approval_modal.is_some() {
        (Cow::Borrowed("APPROVAL"), Color::Yellow)
    } else if let Some(retry) = &app.retry_status {
        (Cow::Borrowed(retry.as_str()), Color::Yellow)
    } else if app.compacting {
        (Cow::Borrowed("COMPACTING"), Color::Yellow)
    } else if app.busy {
        (Cow::Borrowed("WORKING"), Color::Cyan)
    } else {
        (Cow::Borrowed("IDLE"), Color::Green)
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
            state_label,
            Style::default()
                .fg(state_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" | ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{}:{}", app.provider_label, app.model),
            Style::default().fg(Color::White),
        ),
    ];

    if let Some(effort) = app.reasoning_effort {
        spans.push(Span::styled(
            format!(" [{}]", effort.as_str()),
            Style::default().fg(Color::Magenta),
        ));
    }

    if let Some(step) = app.latest_step_usage
        && !step.is_empty()
    {
        spans.push(Span::styled(" | ", Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(
            format!("ctx {}", format_compact_tokens(step.context_tokens())),
            Style::default().fg(Color::Yellow),
        ));
        if step.cache_read_tokens > 0 && step.input_tokens > 0 {
            let pct = step
                .cache_read_tokens
                .saturating_mul(100)
                .checked_div(step.input_tokens)
                .unwrap_or(0)
                .min(100);
            spans.push(Span::styled(
                format!(" ({pct}% hit)"),
                Style::default().fg(Color::Green),
            ));
        }
    }

    spans.extend([
        Span::styled(" | ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            app.workspace_label.as_str(),
            Style::default().fg(Color::Blue),
        ),
        Span::styled(" | ", Style::default().fg(Color::DarkGray)),
        Span::styled(session_short, Style::default().fg(Color::DarkGray)),
    ]);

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

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn render_transcript(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(Style::default().fg(Color::DarkGray));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        app.transcript_viewport_height = 0;
        return;
    }

    app.transcript_viewport_height = inner.height as usize;
    let logical_lines = build_transcript_lines(&app.transcript);
    let wrapped = wrap_styled_lines(logical_lines, inner.width as usize);
    let total_visual_lines = wrapped.len();

    let max_scroll = total_visual_lines.saturating_sub(inner.height as usize);
    app.max_scroll = max_scroll;
    if app.follow_tail || app.scroll_offset > max_scroll {
        app.scroll_offset = max_scroll;
    }

    let visible: Vec<Line<'_>> = wrapped
        .into_iter()
        .skip(app.scroll_offset)
        .take(inner.height as usize)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn build_transcript_lines(items: &[TranscriptItem]) -> Vec<Line<'_>> {
    if items.is_empty() {
        return vec![
            Line::from(""),
            Line::from(Span::styled(
                "Ready. Type a prompt below and press Enter.",
                Style::default().fg(Color::DarkGray),
            )),
        ];
    }

    let mut lines: Vec<Line<'_>> = Vec::new();
    for item in items {
        match item {
            TranscriptItem::User(text) => {
                lines.push(Line::from(Span::styled(
                    "You",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )));
                for line in text.split('\n') {
                    lines.push(Line::from(strip_ansi_escapes(line)));
                }
                lines.push(Line::from(""));
            }
            TranscriptItem::Thinking { content, expanded } => {
                let arrow = if *expanded { "▾ " } else { "▸ " };
                let line_count = content.lines().count().max(1);
                lines.push(Line::from(vec![
                    Span::styled(arrow, Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        "[thinking] ",
                        Style::default()
                            .fg(Color::Magenta)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{line_count} lines (Ctrl+T to toggle)"),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]));
                if *expanded {
                    let mut shown = 0usize;
                    let mut total = 0usize;
                    for thought_line in content.lines() {
                        total += 1;
                        if shown < MAX_EXPANDED_TOOL_OUTPUT_LINES {
                            lines.push(Line::from(vec![
                                Span::raw("  "),
                                Span::styled(
                                    strip_ansi_escapes(thought_line),
                                    Style::default()
                                        .fg(Color::DarkGray)
                                        .add_modifier(Modifier::ITALIC),
                                ),
                            ]));
                            shown += 1;
                        }
                    }
                    let omitted = total.saturating_sub(shown);
                    if omitted > 0 {
                        lines.push(Line::from(Span::styled(
                            format!("  ... [{omitted} more lines omitted]"),
                            Style::default().fg(Color::Yellow),
                        )));
                    }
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
                lines.extend(render_markdown_lines(text));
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
                let arrow = if *expanded { "▾ " } else { "▸ " };
                let (badge, badge_color) = match status {
                    ToolStatus::Running => ("[running] ", Color::Yellow),
                    ToolStatus::Succeeded => ("[ok] ", Color::Green),
                    ToolStatus::Failed => ("[err] ", Color::Red),
                };
                lines.push(Line::from(vec![
                    Span::styled(arrow, Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        badge,
                        Style::default()
                            .fg(badge_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        strip_ansi_escapes(summary),
                        Style::default().fg(Color::White),
                    ),
                ]));

                if *expanded {
                    if let Some(diff) = diff_preview {
                        for diff_line in diff.lines() {
                            lines.push(style_diff_line(diff_line));
                        }
                    }
                    if !output.is_empty() {
                        let mut shown = 0usize;
                        let mut total = 0usize;
                        for out_line in output.lines() {
                            total += 1;
                            if shown < MAX_EXPANDED_TOOL_OUTPUT_LINES {
                                let clean = strip_ansi_escapes(out_line);
                                lines.push(Line::from(vec![
                                    Span::raw("  "),
                                    Span::styled(clean, Style::default().fg(Color::DarkGray)),
                                ]));
                                shown += 1;
                            }
                        }
                        let omitted = total.saturating_sub(shown);
                        if omitted > 0 {
                            lines.push(Line::from(Span::styled(
                                format!("  ... [{omitted} more lines omitted]"),
                                Style::default().fg(Color::Yellow),
                            )));
                        }
                    }
                } else if *status == ToolStatus::Running && !output.is_empty() {
                    let all_lines: Vec<&str> = output.lines().collect();
                    let skipped = all_lines.len().saturating_sub(MAX_RUNNING_TOOL_TAIL_LINES);
                    if skipped > 0 {
                        lines.push(Line::from(Span::styled(
                            format!("  ... [{skipped} earlier lines]"),
                            Style::default().fg(Color::DarkGray),
                        )));
                    }
                    for out_line in &all_lines[skipped..] {
                        let clean = strip_ansi_escapes(out_line);
                        lines.push(Line::from(vec![
                            Span::raw("  "),
                            Span::styled(clean, Style::default().fg(Color::DarkGray)),
                        ]));
                    }
                }
                lines.push(Line::from(""));
            }
            TranscriptItem::Compacted { summary, expanded } => {
                let arrow = if *expanded { "▾ " } else { "▸ " };
                lines.push(Line::from(vec![
                    Span::styled("─── ", Style::default().fg(Color::DarkGray)),
                    Span::styled(arrow, Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        "[context compacted] ",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        "(Ctrl+T to toggle summary) ───",
                        Style::default().fg(Color::DarkGray),
                    ),
                ]));
                if *expanded {
                    let mut shown = 0usize;
                    let mut total = 0usize;
                    for summary_line in summary.lines() {
                        total += 1;
                        if shown < MAX_EXPANDED_TOOL_OUTPUT_LINES {
                            lines.push(Line::from(vec![
                                Span::raw("  "),
                                Span::styled(
                                    strip_ansi_escapes(summary_line),
                                    Style::default().fg(Color::DarkGray),
                                ),
                            ]));
                            shown += 1;
                        }
                    }
                    let omitted = total.saturating_sub(shown);
                    if omitted > 0 {
                        lines.push(Line::from(Span::styled(
                            format!("  ... [{omitted} more lines omitted]"),
                            Style::default().fg(Color::Yellow),
                        )));
                    }
                }
                lines.push(Line::from(""));
            }
            TranscriptItem::Notice(msg) => {
                for (i, line) in msg.split('\n').enumerate() {
                    if i == 0 {
                        lines.push(Line::from(vec![
                            Span::styled(
                                "[info] ",
                                Style::default()
                                    .fg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                strip_ansi_escapes(line),
                                Style::default().fg(Color::White),
                            ),
                        ]));
                    } else {
                        lines.push(Line::from(Span::styled(
                            strip_ansi_escapes(line),
                            Style::default().fg(Color::Gray),
                        )));
                    }
                }
                lines.push(Line::from(""));
            }
            TranscriptItem::Error(reason) => {
                for (i, line) in reason.split('\n').enumerate() {
                    if i == 0 {
                        lines.push(Line::from(vec![
                            Span::styled(
                                "Error: ",
                                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(strip_ansi_escapes(line), Style::default().fg(Color::Red)),
                        ]));
                    } else {
                        lines.push(Line::from(Span::styled(
                            strip_ansi_escapes(line),
                            Style::default().fg(Color::Red),
                        )));
                    }
                }
                lines.push(Line::from(""));
            }
        }
    }
    lines
}

pub(super) fn style_diff_line(line: &str) -> Line<'_> {
    let clean = strip_ansi_escapes(line);
    let style = if clean.starts_with('+') && !clean.starts_with("+++") {
        Style::default().fg(Color::Green)
    } else if clean.starts_with('-') && !clean.starts_with("---") {
        Style::default().fg(Color::Red)
    } else if clean.starts_with("@@") {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    Line::from(vec![Span::raw("  "), Span::styled(clean, style)])
}

pub(super) struct ComposerLayout<'a> {
    pub(super) lines: Vec<&'a str>,
    pub(super) cursor_row: usize,
    pub(super) cursor_col: usize,
}

pub(super) fn layout_composer(text: &str, cursor_byte: usize, width: usize) -> ComposerLayout<'_> {
    let max_w = width.max(1);
    let clamped_cursor = cursor_byte.min(text.len());
    let mut lines: Vec<&str> = Vec::new();
    let mut cursor_row = 0usize;
    let mut cursor_col = 0usize;
    let mut found_cursor = false;

    let mut logical_offset = 0usize;
    for logical in text.split('\n') {
        let logical_end = logical_offset + logical.len();
        let ranges = wrap_line_ranges(logical, max_w);
        let row_base = lines.len();

        for (start, end) in &ranges {
            lines.push(&logical[*start..*end]);
        }

        if !found_cursor && clamped_cursor >= logical_offset && clamped_cursor <= logical_end {
            let rel_cursor = clamped_cursor - logical_offset;
            let mut chosen_idx = 0usize;
            for (idx, (start, _end)) in ranges.iter().enumerate() {
                if rel_cursor >= *start {
                    chosen_idx = idx;
                } else {
                    break;
                }
            }
            let (seg_start, _) = ranges[chosen_idx];
            cursor_row = row_base + chosen_idx;
            cursor_col = UnicodeWidthStr::width(&logical[seg_start..rel_cursor]);
            found_cursor = true;
        }

        logical_offset = logical_end + 1;
    }

    if lines.is_empty() {
        lines.push("");
    }

    ComposerLayout {
        lines,
        cursor_row,
        cursor_col,
    }
}

fn render_queue_banner(frame: &mut Frame, area: Rect, app: &AppState) {
    if area.width == 0 || area.height == 0 || app.queued_prompts.is_empty() {
        return;
    }
    let count = app.queued_prompts.len();
    let badge = if app.queue_paused {
        format!(" [queued: {count} · paused] ")
    } else {
        format!(" [queued: {count}] ")
    };
    let badge_color = if app.queue_paused {
        Color::Yellow
    } else {
        Color::Cyan
    };
    let next_preview = app
        .queued_prompts
        .front()
        .map(|s| {
            let clean = strip_ansi_escapes(s);
            clean.split_whitespace().collect::<Vec<_>>().join(" ")
        })
        .unwrap_or_default();
    let hint = " (Esc pop)";
    let used = UnicodeWidthStr::width(badge.as_str()) + UnicodeWidthStr::width(hint);
    let avail = (area.width as usize).saturating_sub(used);
    let preview_truncated = truncate_display_width(&next_preview, avail);

    let line = Line::from(vec![
        Span::styled(
            badge,
            Style::default()
                .fg(badge_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(preview_truncated, Style::default().fg(Color::White)),
        Span::styled(hint, Style::default().fg(Color::DarkGray)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn truncate_display_width(text: &str, max_width: usize) -> String {
    if max_width == 0 || text.is_empty() {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let budget = max_width - 1;
    let mut used = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        used += w;
        out.push(ch);
    }
    out.push('…');
    out
}

fn style_composer_segment<'a>(seg: &'a str, tokens: &[&'a str]) -> Line<'a> {
    if tokens.is_empty() {
        return Line::from(seg);
    }
    let mut spans = Vec::new();
    let mut pos = 0usize;
    while pos < seg.len() {
        let rest = &seg[pos..];
        let earliest = tokens
            .iter()
            .filter_map(|tok| rest.find(tok).map(|rel| (rel, *tok)))
            .min_by_key(|(rel, _)| *rel);
        if let Some((rel, tok)) = earliest {
            if rel > 0 {
                spans.push(Span::raw(&rest[..rel]));
            }
            spans.push(Span::styled(
                tok,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
            pos += rel + tok.len();
        } else {
            spans.push(Span::raw(rest));
            break;
        }
    }
    Line::from(spans)
}

fn render_composer(frame: &mut Frame, area: Rect, app: &AppState, layout: &ComposerLayout<'_>) {
    let stash_tag = if app.composer.has_manual_stash() {
        "[stashed] "
    } else {
        ""
    };
    let title = if app.compacting {
        format!(" Prompt {stash_tag}(compacting — Ctrl+C to cancel) ")
    } else if app.busy {
        format!(" Prompt {stash_tag}(working — Enter queues · Ctrl+C to cancel) ")
    } else if app.composer.has_manual_stash() {
        " Prompt [stashed] ".to_string()
    } else {
        " Prompt ".to_string()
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
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let visible_height = inner.height as usize;
    let scroll_y = layout
        .cursor_row
        .saturating_sub(visible_height.saturating_sub(1));

    if app.composer.text().is_empty() && !app.busy {
        let placeholder = Paragraph::new(Span::styled(
            "Ask Oops to inspect, edit, or run commands...",
            Style::default().fg(Color::DarkGray),
        ));
        frame.render_widget(placeholder, inner);
    } else {
        let tokens = app.composer.active_paste_tokens();
        let visible_lines: Vec<Line<'_>> = layout
            .lines
            .iter()
            .skip(scroll_y)
            .take(visible_height)
            .map(|&seg| style_composer_segment(seg, &tokens))
            .collect();
        frame.render_widget(Paragraph::new(visible_lines), inner);
    }

    if app.help_modal.is_none()
        && app.copy_modal.is_none()
        && app.approval_modal.is_none()
        && app.sessions_modal.is_none()
    {
        let vis_row = layout.cursor_row.saturating_sub(scroll_y);
        let cx = inner.x + (layout.cursor_col as u16).min(inner.width.saturating_sub(1));
        let cy = inner.y + (vis_row as u16).min(inner.height.saturating_sub(1));
        frame.set_cursor_position(Position::new(cx, cy));
    }
}

fn render_footer(frame: &mut Frame, area: Rect, app: &AppState) {
    if let Some(notice) = &app.footer_notice {
        let footer = Paragraph::new(Span::styled(
            format!(" {notice} "),
            Style::default().fg(Color::Yellow),
        ));
        frame.render_widget(footer, area);
        return;
    }

    let hint = if app.help_modal.is_some() {
        " [↑/↓/j/k/PgUp/PgDn] Scroll help · [?/Esc/q] Close "
    } else if app.copy_modal.is_some() {
        " [↑/↓/j/k] Select block · [Enter] Copy via OSC 52 · [Esc/q] Close "
    } else if app.approval_modal.is_some() {
        " [a] Allow once · [s] Allow session · [d/Esc] Deny · [r] Reason · [↑/↓] Scroll · [Ctrl+C] Cancel "
    } else if app.sessions_modal.is_some() {
        " [↑/↓/j/k] Select session · [Enter] Switch · [Esc/q/Ctrl+C] Close "
    } else if app.completion_popup.is_some() {
        " [↑/↓/Ctrl+P/N] Select · [Tab/Enter] Complete · [Esc] Dismiss "
    } else {
        " Enter send · / commands · @path · ? help · ↑/↓ history · Ctrl+T toggle · Ctrl+C cancel/quit "
    };
    let footer = Paragraph::new(Span::styled(hint, Style::default().fg(Color::DarkGray)));
    frame.render_widget(footer, area);
}

pub(super) fn strip_ansi_escapes(input: &str) -> Cow<'_, str> {
    if !input.chars().any(char::is_control) {
        return Cow::Borrowed(input);
    }

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI: ESC [ params/intermediates (0x20..=0x3f) final (0x40..=0x7e)
                    i += 1;
                    while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                }
                b']' => {
                    // OSC: terminated by BEL (0x07), ST (ESC \), or 8-bit ST (0xC2 0x9C)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        if bytes[i] == 0xc2 && i + 1 < bytes.len() && bytes[i + 1] == 0x9c {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                0x40..=0x5f => {
                    i += 1;
                }
                _ => {}
            }
            continue;
        }

        if bytes[i] == b'\t' {
            out.push_str("    ");
            i += 1;
            continue;
        }

        let Some(ch) = input.get(i..).and_then(|s| s.chars().next()) else {
            break;
        };
        if ch == '\u{009b}' {
            // 8-bit C1 CSI: skip params/intermediates (0x20..=0x3f) and final (0x40..=0x7e).
            i += ch.len_utf8();
            while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            continue;
        }
        if ch.is_control() {
            i += ch.len_utf8();
            continue;
        }

        let start = i;
        i += ch.len_utf8();
        while i < bytes.len() {
            let b = bytes[i];
            if b < 0x20 || b == 0x7f {
                break;
            }
            if b < 0x80 {
                i += 1;
            } else {
                let Some(next_ch) = input.get(i..).and_then(|s| s.chars().next()) else {
                    break;
                };
                if next_ch.is_control() {
                    break;
                }
                i += next_ch.len_utf8();
            }
        }
        if let Some(seg) = input.get(start..i) {
            out.push_str(seg);
        }
    }

    Cow::Owned(out)
}

pub(super) fn wrap_styled_lines<'a>(lines: Vec<Line<'a>>, max_width: usize) -> Vec<Line<'a>> {
    let max_w = max_width.max(1);
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        wrap_styled_line_into(line, max_w, &mut out);
    }
    out
}

fn wrap_styled_line_into<'a>(line: Line<'a>, max_w: usize, out: &mut Vec<Line<'a>>) {
    if line.spans.is_empty() || line.width() <= max_w {
        out.push(line);
        return;
    }

    if line.spans.len() == 1 {
        if let Some(span) = line.spans.into_iter().next() {
            let style = line.style.patch(span.style);
            match span.content {
                Cow::Borrowed(text) => {
                    for (start, end) in wrap_line_ranges(text, max_w) {
                        out.push(Line::from(Span::styled(&text[start..end], style)));
                    }
                }
                Cow::Owned(text) => {
                    for (start, end) in wrap_line_ranges(&text, max_w) {
                        out.push(Line::from(Span::styled(
                            text[start..end].to_string(),
                            style,
                        )));
                    }
                }
            }
        }
        return;
    }

    let mut full = String::new();
    let mut span_bounds: Vec<(usize, usize, Style)> = Vec::with_capacity(line.spans.len());
    for span in &line.spans {
        let start = full.len();
        full.push_str(span.content.as_ref());
        span_bounds.push((start, full.len(), line.style.patch(span.style)));
    }

    for (row_start, row_end) in wrap_line_ranges(&full, max_w) {
        let mut row_spans = Vec::new();
        for &(s_start, s_end, style) in &span_bounds {
            let ov_start = row_start.max(s_start);
            let ov_end = row_end.min(s_end);
            if ov_start < ov_end {
                row_spans.push(Span::styled(full[ov_start..ov_end].to_string(), style));
            }
        }
        out.push(Line::from(row_spans));
    }
}

fn wrap_line_ranges(text: &str, max_width: usize) -> Vec<(usize, usize)> {
    let max_w = max_width.max(1);
    if text.is_empty() {
        return vec![(0, 0)];
    }

    let mut ranges = Vec::new();
    let mut line_start = 0usize;
    let mut line_w = 0usize;
    let mut last_break: Option<usize> = None;

    for (idx, ch) in text.char_indices() {
        let ch_w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if line_w > 0 && line_w + ch_w > max_w {
            if let Some(break_pos) = last_break.filter(|&p| p > line_start) {
                ranges.push((line_start, break_pos));
                line_start = break_pos;
                line_w = UnicodeWidthStr::width(&text[line_start..idx]);
                last_break = None;
                if line_w > 0 && line_w + ch_w > max_w {
                    ranges.push((line_start, idx));
                    line_start = idx;
                    line_w = 0;
                }
            } else {
                ranges.push((line_start, idx));
                line_start = idx;
                line_w = 0;
            }
        }
        line_w += ch_w;
        if ch.is_whitespace() && !text[line_start..idx].trim().is_empty() {
            last_break = Some(idx + ch.len_utf8());
        }
    }

    if line_start < text.len() || ranges.is_empty() {
        ranges.push((line_start, text.len()));
    }
    ranges
}
