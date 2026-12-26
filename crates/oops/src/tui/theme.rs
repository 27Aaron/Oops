use oops_proto::PermissionMode;
use ratatui::style::{Color, Modifier, Style};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Theme {
    pub(crate) no_color: bool,
}

impl Theme {
    pub(crate) const fn new(no_color: bool) -> Self {
        Self { no_color }
    }

    pub(crate) fn fg(self, color: Color) -> Style {
        if self.no_color {
            Style::default()
        } else {
            Style::default().fg(color)
        }
    }

    pub(crate) fn brand(self) -> Style {
        self.fg(Color::Cyan).add_modifier(Modifier::BOLD)
    }

    pub(crate) fn accent(self) -> Style {
        self.fg(Color::Cyan)
    }

    pub(crate) fn accent_bold(self) -> Style {
        self.fg(Color::Cyan).add_modifier(Modifier::BOLD)
    }

    pub(crate) fn muted(self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::DIM)
        } else {
            Style::default().fg(Color::DarkGray)
        }
    }

    pub(crate) fn rule(self) -> Style {
        self.muted()
    }

    pub(crate) fn border_idle(self) -> Style {
        self.muted()
    }

    pub(crate) fn border_busy(self) -> Style {
        self.fg(Color::Yellow)
    }

    pub(crate) fn border_slash(self) -> Style {
        self.fg(Color::Cyan)
    }

    pub(crate) fn border_approval(self) -> Style {
        self.fg(Color::Yellow)
    }

    pub(crate) fn user_gutter(self) -> Style {
        self.fg(Color::Cyan).add_modifier(Modifier::BOLD)
    }

    pub(crate) fn user_text(self) -> Style {
        Style::default().add_modifier(Modifier::BOLD)
    }

    pub(crate) fn steer_gutter(self) -> Style {
        self.fg(Color::Yellow).add_modifier(Modifier::BOLD)
    }

    pub(crate) fn thinking_header(self) -> Style {
        self.muted().add_modifier(Modifier::ITALIC)
    }

    pub(crate) fn thinking_body(self) -> Style {
        self.muted().add_modifier(Modifier::ITALIC)
    }

    pub(crate) fn tool_running(self) -> Style {
        self.fg(Color::Yellow).add_modifier(Modifier::BOLD)
    }

    pub(crate) fn tool_ok(self) -> Style {
        self.fg(Color::Green).add_modifier(Modifier::BOLD)
    }

    pub(crate) fn tool_err(self) -> Style {
        self.fg(Color::Red).add_modifier(Modifier::BOLD)
    }

    pub(crate) fn tool_verb(self) -> Style {
        Style::default().add_modifier(Modifier::BOLD)
    }

    pub(crate) fn tool_meta(self) -> Style {
        self.muted()
    }

    pub(crate) fn tool_output(self) -> Style {
        self.muted()
    }

    pub(crate) fn tool_output_err(self) -> Style {
        self.fg(Color::Red)
    }

    pub(crate) fn diff_add(self) -> Style {
        self.fg(Color::Green)
    }

    pub(crate) fn diff_del(self) -> Style {
        self.fg(Color::Red)
    }

    pub(crate) fn diff_hunk(self) -> Style {
        self.fg(Color::Cyan)
    }

    pub(crate) fn notice(self, is_error: bool) -> Style {
        if is_error {
            self.fg(Color::Red)
        } else {
            self.fg(Color::Yellow)
        }
    }

    pub(crate) fn toast(self) -> Style {
        self.fg(Color::Cyan).add_modifier(Modifier::BOLD)
    }

    pub(crate) fn selected_row(self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD)
        }
    }

    pub(crate) fn selected_danger(self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::Red)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD)
        }
    }

    pub(crate) fn selected_ok(self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD)
        }
    }

    pub(crate) fn key_hint(self) -> Style {
        Style::default().add_modifier(Modifier::BOLD)
    }

    pub(crate) fn placeholder(self) -> Style {
        self.muted()
    }

    pub(crate) fn queued_badge(self) -> Style {
        self.fg(Color::Yellow).add_modifier(Modifier::BOLD)
    }

    pub(crate) fn scroll_badge(self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        }
    }

    pub(crate) fn mode_style(self, mode: PermissionMode) -> Style {
        let color = match mode {
            PermissionMode::Default => Color::Cyan,
            PermissionMode::AutoEdit => Color::Yellow,
            PermissionMode::Yolo => Color::Red,
        };
        self.fg(color).add_modifier(Modifier::BOLD)
    }

    pub(crate) fn todo_completed(self) -> Style {
        self.fg(Color::Green)
    }

    pub(crate) fn todo_active(self) -> Style {
        self.fg(Color::Yellow).add_modifier(Modifier::BOLD)
    }
}

pub(crate) fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let tenths = tokens / 100_000;
        let whole = tenths / 10;
        let frac = tenths % 10;
        if frac == 0 || whole >= 100 {
            format!("{whole}M")
        } else {
            format!("{whole}.{frac}M")
        }
    } else if tokens >= 1_000 {
        let tenths = tokens / 100;
        let whole = tenths / 10;
        let frac = tenths % 10;
        if frac == 0 || whole >= 100 {
            format!("{whole}k")
        } else {
            format!("{whole}.{frac}k")
        }
    } else {
        tokens.to_string()
    }
}

pub(crate) fn shorten_workspace_path(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let home = std::env::var("HOME").ok();
    let tilde_path = match home.as_deref() {
        Some(h) if !h.is_empty() && raw == h => "~".to_owned(),
        Some(h) if !h.is_empty() && raw.starts_with(h) && raw[h.len()..].starts_with('/') => {
            format!("~{}", &raw[h.len()..])
        }
        _ => raw.to_owned(),
    };

    if tilde_path.chars().count() <= max_chars {
        return tilde_path;
    }

    let tail = tilde_path
        .rsplit('/')
        .find(|seg| !seg.is_empty())
        .unwrap_or(&tilde_path);
    let candidate = format!("…/{tail}");
    if candidate.chars().count() <= max_chars {
        return candidate;
    }
    let keep = max_chars.saturating_sub(1);
    let trimmed: String = tail.chars().take(keep).collect();
    format!("{trimmed}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_token_counts_compactly() {
        assert_eq!(format_compact_tokens(0), "0");
        assert_eq!(format_compact_tokens(999), "999");
        assert_eq!(format_compact_tokens(1_000), "1k");
        assert_eq!(format_compact_tokens(1_250), "1.2k");
        assert_eq!(format_compact_tokens(12_400), "12.4k");
        assert_eq!(format_compact_tokens(200_000), "200k");
        assert_eq!(format_compact_tokens(1_500_000), "1.5M");
    }

    #[test]
    fn no_color_theme_never_sets_fg_or_bg_colors() {
        let theme = Theme::new(true);
        let styles = [
            theme.brand(),
            theme.accent(),
            theme.accent_bold(),
            theme.muted(),
            theme.border_idle(),
            theme.border_busy(),
            theme.border_slash(),
            theme.border_approval(),
            theme.user_gutter(),
            theme.steer_gutter(),
            theme.tool_running(),
            theme.tool_ok(),
            theme.tool_err(),
            theme.diff_add(),
            theme.diff_del(),
            theme.diff_hunk(),
            theme.notice(true),
            theme.notice(false),
            theme.toast(),
            theme.selected_row(),
            theme.selected_danger(),
            theme.selected_ok(),
            theme.scroll_badge(),
            theme.mode_style(PermissionMode::Default),
            theme.mode_style(PermissionMode::AutoEdit),
            theme.mode_style(PermissionMode::Yolo),
        ];
        for style in styles {
            assert_eq!(style.fg, None);
            assert_eq!(style.bg, None);
        }
    }
}
