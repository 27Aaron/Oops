use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::terminal_text::{sanitize_command_line, strip_ansi_escapes};
use crate::tui::app::{ToolStatus, TranscriptItem};
use crate::tui::markdown::render_markdown_lines;

const MAX_EXPANDED_TOOL_OUTPUT_LINES: usize = 40;
const MAX_RUNNING_TOOL_TAIL_LINES: usize = 8;

pub(super) fn build_transcript_lines(items: &[TranscriptItem]) -> Vec<Line<'_>> {
    if items.is_empty() {
        return vec![
            Line::from(""),
            Line::from(Span::styled(
                "Ready. Type a prompt below and press Enter (or ! for local shell).",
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
                    push_bounded_lines(
                        &mut lines,
                        content,
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    );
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
                duration_ms,
                expanded,
                ..
            } => {
                let arrow = if *expanded { "▾ " } else { "▸ " };
                let (badge, badge_color) = match status {
                    ToolStatus::Running => ("[running] ", Color::Yellow),
                    ToolStatus::Succeeded => ("[ok] ", Color::Green),
                    ToolStatus::Failed => ("[err] ", Color::Red),
                };
                let mut header = vec![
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
                ];
                if let Some(ms) = duration_ms {
                    header.push(Span::styled(
                        format!(" ({})", format_elapsed_ms(*ms)),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                lines.push(Line::from(header));

                if *expanded {
                    if let Some(diff) = diff_preview {
                        for diff_line in diff.lines() {
                            lines.push(style_diff_line(diff_line));
                        }
                    }
                    if !output.is_empty() {
                        let display_out =
                            oops_agent::media::redact_image_blocks_for_display(output);
                        push_bounded_lines_owned(
                            &mut lines,
                            display_out,
                            Style::default().fg(Color::DarkGray),
                        );
                    }
                } else if *status == ToolStatus::Running && !output.is_empty() {
                    push_running_tail(&mut lines, output);
                }
                lines.push(Line::from(""));
            }
            TranscriptItem::LocalShell {
                command,
                output,
                status,
                expanded,
            } => {
                let arrow = if *expanded { "▾ " } else { "▸ " };
                let (status_tag, status_color) = match status {
                    ToolStatus::Running => ("…", Color::Yellow),
                    ToolStatus::Succeeded => ("✓", Color::Green),
                    ToolStatus::Failed => ("✗", Color::Red),
                };
                let safe_cmd = sanitize_command_line(command, false);
                let mut header = vec![
                    Span::styled(arrow, Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        "[! shell] ",
                        Style::default()
                            .fg(Color::Magenta)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(safe_cmd, Style::default().fg(Color::White)),
                    Span::raw(" "),
                    Span::styled(
                        status_tag,
                        Style::default()
                            .fg(status_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                ];
                if !*expanded && *status != ToolStatus::Running && !output.is_empty() {
                    let count = output.lines().count();
                    header.push(Span::styled(
                        format!(" ({count} lines — Ctrl+T to toggle)"),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                lines.push(Line::from(header));

                if *expanded {
                    if !output.is_empty() {
                        let display_out =
                            oops_agent::media::redact_image_blocks_for_display(output);
                        push_bounded_lines_owned(
                            &mut lines,
                            display_out,
                            Style::default().fg(Color::DarkGray),
                        );
                    }
                } else if *status == ToolStatus::Running && !output.is_empty() {
                    push_running_tail(&mut lines, output);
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
                    push_bounded_lines(&mut lines, summary, Style::default().fg(Color::DarkGray));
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

fn push_bounded_lines<'a>(lines: &mut Vec<Line<'a>>, text: &'a str, style: Style) {
    let mut shown = 0usize;
    let mut total = 0usize;
    for raw_line in text.lines() {
        total += 1;
        if shown < MAX_EXPANDED_TOOL_OUTPUT_LINES {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(strip_ansi_escapes(raw_line), style),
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

fn push_bounded_lines_owned(lines: &mut Vec<Line<'_>>, text: String, style: Style) {
    let mut shown = 0usize;
    let mut total = 0usize;
    for raw_line in text.lines() {
        total += 1;
        if shown < MAX_EXPANDED_TOOL_OUTPUT_LINES {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(strip_ansi_escapes(raw_line).into_owned(), style),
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

fn push_running_tail<'a>(lines: &mut Vec<Line<'a>>, output: &'a str) {
    let all_lines: Vec<&str> = output.lines().collect();
    let skipped = all_lines.len().saturating_sub(MAX_RUNNING_TOOL_TAIL_LINES);
    if skipped > 0 {
        lines.push(Line::from(Span::styled(
            format!("  ... [{skipped} earlier lines]"),
            Style::default().fg(Color::DarkGray),
        )));
    }
    for out_line in &all_lines[skipped..] {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                strip_ansi_escapes(out_line),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }
}

pub(super) fn format_elapsed_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        let secs = ms / 1_000;
        format!("{}m{}s", secs / 60, secs % 60)
    }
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
