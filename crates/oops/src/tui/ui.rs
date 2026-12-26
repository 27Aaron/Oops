use std::time::Instant;

use oops_proto::TodoStatus;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use crate::interactive::{compact_one_line, sanitize_terminal_text};
use crate::tui::app::{ActiveOverlay, App};
use crate::tui::editor::InputLayout;
use crate::tui::theme::{Theme, format_compact_tokens, shorten_workspace_path};
use crate::tui::ui_overlays::{
    compute_approval_card_height, compute_slash_palette_height, compute_tree_picker_height,
    render_approval_card, render_help_overlay, render_slash_palette, render_tree_picker,
};
use crate::tui::ui_transcript::render_transcript;

const MAX_VISIBLE_INPUT_LINES: usize = 6;
const MAX_VISIBLE_TODO_ITEMS: usize = 5;
const MIN_HEIGHT_FOR_TODO_STRIP: u16 = 12;

pub fn render(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    let now = Instant::now();
    let theme = Theme::new(app.no_color);
    let show_top_rule = area.height >= 8;

    let has_approval = !app.pending_approvals.is_empty();
    let has_tree_picker = !has_approval && matches!(app.overlay, ActiveOverlay::TreePicker(_));

    let palette_candidates = if !has_approval && matches!(app.overlay, ActiveOverlay::None) {
        app.slash_palette.candidates(app.input())
    } else {
        Vec::new()
    };

    // 底部交互区域布局：审批卡片、分支选择器或常规输入框互斥占用底栏上方空间。
    let input_content_width = area.width.saturating_sub(4).max(1) as usize;
    let input_layout = app.editor.layout(input_content_width);
    let visible_input_lines = input_layout.lines.len().clamp(1, MAX_VISIBLE_INPUT_LINES) as u16;
    let input_box_height = visible_input_lines.saturating_add(2);

    let dock_height = if has_approval {
        compute_approval_card_height(area.height)
    } else if has_tree_picker {
        let count = match &app.overlay {
            ActiveOverlay::TreePicker(p) => p.nodes.len(),
            _ => 0,
        };
        compute_tree_picker_height(count, area.height)
    } else {
        input_box_height
    };

    let fixed_chrome = 1u16
        .saturating_add(u16::from(show_top_rule))
        .saturating_add(dock_height)
        .saturating_add(1);
    let remaining_for_mid = area.height.saturating_sub(fixed_chrome);

    let palette_height = if !has_approval && !has_tree_picker {
        compute_slash_palette_height(
            palette_candidates.len(),
            remaining_for_mid.saturating_sub(3),
        )
    } else {
        0
    };

    let queue_height = if !has_approval
        && !has_tree_picker
        && !app.queued_follow_ups.is_empty()
        && remaining_for_mid.saturating_sub(palette_height) >= 4
    {
        1
    } else {
        0
    };

    let todo_strip_height = if !has_approval && !has_tree_picker && palette_height == 0 {
        compute_todo_strip_height(
            area.height,
            remaining_for_mid.saturating_sub(queue_height),
            app.todos.len(),
        )
    } else {
        0
    };

    let mut constraints = Vec::with_capacity(8);
    constraints.push(Constraint::Length(1));
    if show_top_rule {
        constraints.push(Constraint::Length(1));
    }
    constraints.push(Constraint::Min(0));
    if todo_strip_height > 0 {
        constraints.push(Constraint::Length(todo_strip_height));
    }
    if queue_height > 0 {
        constraints.push(Constraint::Length(queue_height));
    }
    if palette_height > 0 {
        constraints.push(Constraint::Length(palette_height));
    }
    constraints.push(Constraint::Length(dock_height));
    constraints.push(Constraint::Length(1));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let mut slot = 0usize;
    render_header(frame, chunks[slot], app, todo_strip_height == 0, theme);
    slot += 1;

    if show_top_rule {
        render_rule(frame, chunks[slot], theme);
        slot += 1;
    }

    render_transcript(frame, chunks[slot], app, now, theme);
    slot += 1;

    if todo_strip_height > 0 {
        render_todo_strip(frame, chunks[slot], app, theme);
        slot += 1;
    }

    if queue_height > 0 {
        render_queued_strip(frame, chunks[slot], app, theme);
        slot += 1;
    }

    if palette_height > 0 {
        render_slash_palette(
            frame,
            chunks[slot],
            &palette_candidates,
            app.slash_palette.selected,
            theme,
        );
        slot += 1;
    }

    let dock_area = chunks[slot];
    slot += 1;
    let footer_area = chunks[slot];

    if has_approval {
        let queue_len = app.pending_approvals.len();
        if let Some(approval) = app.pending_approvals.front_mut() {
            render_approval_card(frame, dock_area, approval, queue_len, theme);
        }
    } else if has_tree_picker {
        if let ActiveOverlay::TreePicker(picker) = &mut app.overlay {
            render_tree_picker(frame, dock_area, picker, theme);
        }
    } else {
        let is_slash = !palette_candidates.is_empty();
        render_composer(frame, dock_area, app, &input_layout, is_slash, theme);
    }

    render_footer(
        frame,
        footer_area,
        app,
        !palette_candidates.is_empty(),
        now,
        theme,
    );

    if !has_approval && matches!(app.overlay, ActiveOverlay::Help) {
        render_help_overlay(frame, theme);
    }
}

fn compute_todo_strip_height(total_height: u16, mid_available: u16, todo_count: usize) -> u16 {
    if todo_count == 0 || total_height < MIN_HEIGHT_FOR_TODO_STRIP || mid_available < 6 {
        return 0;
    }
    let max_budget = mid_available.saturating_sub(4);
    if max_budget < 2 {
        return 0;
    }
    let desired = (todo_count.min(MAX_VISIBLE_TODO_ITEMS) as u16).saturating_add(1);
    desired.min(max_budget)
}

fn render_rule(frame: &mut Frame, area: Rect, theme: Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    frame.render_widget(
        Paragraph::new(Line::styled("─".repeat(area.width as usize), theme.rule())),
        area,
    );
}

fn render_header(frame: &mut Frame, area: Rect, app: &App, show_todos_badge: bool, theme: Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let clean_model = sanitize_terminal_text(&app.model);
    let mut left_spans = vec![
        Span::styled(" ● oops", theme.brand()),
        Span::styled("  ", Style::default()),
        Span::styled(clean_model, Style::default().add_modifier(Modifier::BOLD)),
    ];

    let mut right_spans: Vec<Span<'static>> = Vec::new();
    let ctx_tokens = if app.last_step_input_tokens > 0 {
        app.last_step_input_tokens
    } else {
        app.usage.input_tokens
    };
    if ctx_tokens > 0 || app.usage.output_tokens > 0 {
        let pct = ctx_tokens
            .saturating_mul(100)
            .checked_div(app.context_window)
            .unwrap_or(0)
            .min(100);
        let mut stats = format!(
            "{}/{} ({pct}%)",
            format_compact_tokens(ctx_tokens),
            format_compact_tokens(app.context_window)
        );
        if app.usage.cache_read_input_tokens > 0 && area.width >= 76 {
            stats.push_str(&format!(
                " · cached {}",
                format_compact_tokens(app.usage.cache_read_input_tokens)
            ));
        }
        right_spans.push(Span::styled(stats, theme.muted()));
    } else if let Some(id) = app.session_id.as_ref()
        && area.width >= 60
    {
        right_spans.push(Span::styled(
            sanitize_terminal_text(id.as_str()),
            theme.muted(),
        ));
    }

    if show_todos_badge && !app.todos.is_empty() {
        let completed = app
            .todos
            .iter()
            .filter(|t| t.status == TodoStatus::Completed)
            .count();
        if !right_spans.is_empty() {
            right_spans.push(Span::styled(" · ", theme.muted()));
        }
        right_spans.push(Span::styled(
            format!("todos {completed}/{}", app.todos.len()),
            theme.todo_completed(),
        ));
    }
    if !right_spans.is_empty() {
        right_spans.push(Span::raw(" "));
    }

    let right_width: usize = right_spans.iter().map(Span::width).sum();
    let left_base_width: usize = left_spans.iter().map(Span::width).sum();
    let ws_budget = (area.width as usize)
        .saturating_sub(left_base_width)
        .saturating_sub(right_width)
        .saturating_sub(4);

    if ws_budget >= 8 {
        let clean_ws = sanitize_terminal_text(&app.workspace_display);
        let short_ws = shorten_workspace_path(&clean_ws, ws_budget);
        left_spans.push(Span::styled(format!("  {short_ws}"), theme.muted()));
    }

    let left_total: usize = left_spans.iter().map(Span::width).sum();
    let gap = (area.width as usize).saturating_sub(left_total + right_width);
    if gap > 0 && !right_spans.is_empty() {
        left_spans.push(Span::raw(" ".repeat(gap)));
        left_spans.extend(right_spans);
    }

    frame.render_widget(Paragraph::new(Line::from(left_spans)), area);
}

fn render_todo_strip(frame: &mut Frame, area: Rect, app: &App, theme: Theme) {
    if area.width < 6 || area.height < 2 {
        return;
    }
    let completed = app
        .todos
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    let header_label = format!("─ Todos ({completed}/{}) ", app.todos.len());
    let pad = (area.width as usize).saturating_sub(header_label.chars().count());
    let mut lines = Vec::with_capacity(area.height as usize);
    lines.push(Line::from(vec![
        Span::styled(header_label, theme.muted().add_modifier(Modifier::BOLD)),
        Span::styled("─".repeat(pad), theme.rule()),
    ]));

    let body_rows = area.height.saturating_sub(1) as usize;
    let overflow = app.todos.len() > body_rows;
    let show_count = if overflow {
        body_rows.saturating_sub(1)
    } else {
        app.todos.len().min(body_rows)
    };
    let content_budget = (area.width as usize).saturating_sub(6);

    for item in app.todos.iter().take(show_count) {
        let (icon, icon_style, text_style) = match item.status {
            TodoStatus::Completed => ("✓", theme.todo_completed(), theme.muted()),
            TodoStatus::InProgress => (
                "▸",
                theme.todo_active(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            TodoStatus::Pending => ("○", theme.muted(), Style::default()),
            TodoStatus::Cancelled => ("×", theme.muted(), theme.muted()),
        };
        let label = compact_one_line(&item.content, content_budget);
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("{icon} "), icon_style),
            Span::styled(label, text_style),
        ]));
    }
    if overflow {
        let remaining = app.todos.len().saturating_sub(show_count);
        lines.push(Line::styled(
            format!("  … (+{remaining} more)"),
            theme.muted(),
        ));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn render_queued_strip(frame: &mut Frame, area: Rect, app: &App, theme: Theme) {
    if area.width < 8 || area.height == 0 || app.queued_follow_ups.is_empty() {
        return;
    }
    let count = app.queued_follow_ups.len();
    let prefix = format!("  ↳ Queued ({count}): ");
    let suffix = if count > 1 {
        format!(" (+{} more)", count - 1)
    } else {
        String::new()
    };
    let preview_budget = (area.width as usize)
        .saturating_sub(prefix.chars().count())
        .saturating_sub(suffix.chars().count());
    let first = app
        .queued_follow_ups
        .front()
        .map(|s| compact_one_line(s, preview_budget))
        .unwrap_or_default();

    let line = Line::from(vec![
        Span::styled(prefix, theme.queued_badge()),
        Span::raw(first),
        Span::styled(suffix, theme.muted()),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_composer(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    layout: &InputLayout,
    is_slash: bool,
    theme: Theme,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let border_style = if is_slash {
        theme.border_slash()
    } else if app.busy {
        theme.border_busy()
    } else {
        theme.border_idle()
    };

    let visible_height = area.height.saturating_sub(2) as usize;
    let scroll_y = if visible_height == 0 {
        0
    } else {
        layout
            .cursor_row
            .saturating_add(1)
            .saturating_sub(visible_height)
    };

    let prompt_style = if app.busy {
        theme.border_busy().add_modifier(Modifier::BOLD)
    } else {
        theme.accent_bold()
    };

    let rendered_lines: Vec<Line<'_>> = if app.input().is_empty() {
        let placeholder = if app.busy {
            "Queue follow-up (Enter) or steer immediately (Alt+Enter)…"
        } else {
            "Ask anything, or type / for commands…"
        };
        vec![Line::from(vec![
            Span::styled("❯ ", prompt_style),
            Span::styled(placeholder, theme.placeholder()),
        ])]
    } else {
        layout
            .lines
            .iter()
            .enumerate()
            .map(|(idx, line)| {
                let prefix = if idx == 0 {
                    Span::styled("❯ ", prompt_style)
                } else {
                    Span::raw("  ")
                };
                Line::from(vec![prefix, Span::raw(line.as_str())])
            })
            .collect()
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style);
    let input = Paragraph::new(rendered_lines)
        .block(block)
        .scroll((scroll_y.min(u16::MAX as usize) as u16, 0));
    frame.render_widget(input, area);

    if app.current_approval().is_none()
        && matches!(app.overlay, ActiveOverlay::None)
        && area.width >= 5
        && area.height >= 3
    {
        let max_x = area.x.saturating_add(area.width.saturating_sub(2));
        let max_y = area.y.saturating_add(area.height.saturating_sub(2));
        let rel_row = layout
            .cursor_row
            .saturating_sub(scroll_y)
            .min(u16::MAX as usize) as u16;
        let rel_col = layout.cursor_col.min(u16::MAX as usize) as u16;
        // 左边框 (1) + `❯ ` 提示符宽度 (2) = 3 列起始偏移。
        let cx = area.x.saturating_add(3).saturating_add(rel_col).min(max_x);
        let cy = area.y.saturating_add(1).saturating_add(rel_row).min(max_y);
        frame.set_cursor_position((cx, cy));
    }
}

fn render_footer(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    palette_visible: bool,
    now: Instant,
    theme: Theme,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let mut left_spans = vec![
        Span::raw(" "),
        Span::styled(
            app.permission_mode.to_string(),
            theme.mode_style(app.permission_mode),
        ),
    ];

    if let Some(toast) = app.current_toast(now) {
        left_spans.push(Span::styled("  ·  ", theme.muted()));
        let style = if toast.is_error {
            theme.notice(true)
        } else {
            theme.toast()
        };
        left_spans.push(Span::styled(sanitize_terminal_text(&toast.text), style));
    } else {
        let hint = if app.current_approval().is_some() {
            "  ·  ←/→ select · Enter confirm · ↑/↓ scroll · d feedback · n/Esc deny"
        } else if matches!(app.overlay, ActiveOverlay::TreePicker(_)) {
            "  ·  ↑/↓ select · Enter fork · Esc close"
        } else if matches!(app.overlay, ActiveOverlay::Help) {
            "  ·  Esc close help"
        } else if palette_visible {
            "  ·  ↑/↓ select · Tab complete · Enter run · Esc dismiss"
        } else if app.busy {
            "  ·  Enter queue · Alt+Enter steer · Esc cancel · Shift+Tab mode"
        } else if area.width >= 78 {
            "  ·  Shift+Tab mode · Ctrl+O tools · Ctrl+T thinking · /help"
        } else {
            "  ·  Shift+Tab mode · /help"
        };
        left_spans.push(Span::styled(hint, theme.muted()));
    }

    let right_span = if app.scroll_from_bottom > 0 {
        let label = if app.unseen_output {
            " ↓ New output (End) ".to_owned()
        } else {
            format!(" ↑ {} lines (End) ", app.scroll_from_bottom)
        };
        Some(Span::styled(label, theme.scroll_badge()))
    } else {
        None
    };

    if let Some(badge) = right_span {
        let left_width: usize = left_spans.iter().map(Span::width).sum();
        let right_width = badge.width();
        let gap = (area.width as usize).saturating_sub(left_width + right_width);
        if gap > 0 {
            left_spans.push(Span::raw(" ".repeat(gap)));
            left_spans.push(badge);
        } else {
            left_spans = vec![badge];
        }
    }

    frame.render_widget(Paragraph::new(Line::from(left_spans)), area);
}

#[cfg(test)]
#[path = "ui_tests.rs"]
mod tests;
