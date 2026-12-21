use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::tui::ui::strip_ansi_escapes;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExtractedCodeBlock {
    pub(super) label: String,
    pub(super) content: String,
}

#[must_use]
pub(super) fn render_markdown_lines(input: &str) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut active_fence: Option<char> = None;

    for raw_line in input.split('\n') {
        let clean = strip_ansi_escapes(raw_line).into_owned();
        let trimmed = clean.trim_start();

        if let Some(fence_ch) = active_fence {
            if is_closing_fence(trimmed, fence_ch) {
                out.push(Line::from(Span::styled(
                    "  ╰────────────────────",
                    Style::default().fg(Color::DarkGray),
                )));
                active_fence = None;
            } else {
                out.push(Line::from(vec![
                    Span::styled("  │ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(clean, Style::default().fg(Color::Yellow)),
                ]));
            }
            continue;
        }

        if let Some((fence_ch, lang)) = parse_opening_fence(trimmed) {
            active_fence = Some(fence_ch);
            let header = if lang.is_empty() {
                "  ╭─ code ─────────────".to_string()
            } else {
                format!("  ╭─ {lang} ──────────")
            };
            out.push(Line::from(Span::styled(
                header,
                Style::default().fg(Color::Cyan),
            )));
            continue;
        }

        if is_horizontal_rule(trimmed) {
            out.push(Line::from(Span::styled(
                "────────────────────────",
                Style::default().fg(Color::DarkGray),
            )));
            continue;
        }

        if let Some((level, heading_text)) = parse_heading(trimmed) {
            let color = if level <= 2 { Color::Cyan } else { Color::Blue };
            let style = Style::default().fg(color).add_modifier(Modifier::BOLD);
            let spans = parse_inline_spans(heading_text, style);
            out.push(Line::from(spans));
            continue;
        }

        if let Some(quote_rest) = trimmed
            .strip_prefix("> ")
            .or_else(|| (trimmed == ">").then_some(""))
        {
            let mut spans = vec![Span::styled("│ ", Style::default().fg(Color::DarkGray))];
            spans.extend(parse_inline_spans(
                quote_rest,
                Style::default()
                    .fg(Color::Gray)
                    .add_modifier(Modifier::ITALIC),
            ));
            out.push(Line::from(spans));
            continue;
        }

        let indent_len = clean.len() - trimmed.len();
        let indent = &clean[..indent_len];

        if let Some(item_rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            let mut spans = vec![
                Span::raw(indent.to_string()),
                Span::styled("• ", Style::default().fg(Color::Cyan)),
            ];
            spans.extend(parse_inline_spans(item_rest, Style::default()));
            out.push(Line::from(spans));
            continue;
        }

        if let Some((num_prefix, item_rest)) = parse_ordered_list(trimmed) {
            let mut spans = vec![
                Span::raw(indent.to_string()),
                Span::styled(format!("{num_prefix} "), Style::default().fg(Color::Cyan)),
            ];
            spans.extend(parse_inline_spans(item_rest, Style::default()));
            out.push(Line::from(spans));
            continue;
        }

        out.push(Line::from(parse_inline_spans(&clean, Style::default())));
    }

    out
}

#[must_use]
pub(super) fn extract_code_blocks(input: &str) -> Vec<ExtractedCodeBlock> {
    let mut blocks = Vec::new();
    let mut active_fence: Option<(char, String, Vec<String>)> = None;

    for raw_line in input.split('\n') {
        let trimmed = raw_line.trim_start();
        if let Some((fence_ch, lang, mut lines)) = active_fence.take() {
            if is_closing_fence(trimmed, fence_ch) {
                let content = lines.join("\n");
                let line_count = lines.len();
                let preview = lines
                    .iter()
                    .find(|l| !l.trim().is_empty())
                    .map(|l| l.trim().chars().take(36).collect::<String>())
                    .unwrap_or_default();
                let lang_tag = if lang.is_empty() {
                    "code"
                } else {
                    lang.as_str()
                };
                let label = if preview.is_empty() {
                    format!("{lang_tag} ({line_count} lines)")
                } else {
                    format!("{lang_tag} ({line_count}L): {preview}")
                };
                blocks.push(ExtractedCodeBlock { label, content });
            } else {
                lines.push(raw_line.to_string());
                active_fence = Some((fence_ch, lang, lines));
            }
            continue;
        }

        if let Some((fence_ch, lang)) = parse_opening_fence(trimmed) {
            active_fence = Some((fence_ch, lang.to_string(), Vec::new()));
        }
    }

    blocks
}

fn parse_opening_fence(trimmed: &str) -> Option<(char, &str)> {
    let fence_ch = if trimmed.starts_with("```") {
        '`'
    } else if trimmed.starts_with("~~~") {
        '~'
    } else {
        return None;
    };
    let rest = trimmed.trim_start_matches(fence_ch);
    if trimmed.len() - rest.len() < 3 {
        return None;
    }
    let info = rest.trim();
    if fence_ch == '`' && info.contains('`') {
        return None;
    }
    let lang = info.split_whitespace().next().unwrap_or("");
    Some((fence_ch, lang))
}

fn is_closing_fence(trimmed: &str, fence_ch: char) -> bool {
    let rest = trimmed.trim_start_matches(fence_ch);
    trimmed.len() - rest.len() >= 3 && rest.trim().is_empty()
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() < 3 {
        return false;
    }
    let mut chars = compact.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    matches!(first, '-' | '*' | '_') && chars.all(|c| c == first)
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = trimmed.get(hashes..)?;
    let text = rest.strip_prefix(' ')?;
    Some((hashes, text.trim_end()))
}

fn parse_ordered_list(trimmed: &str) -> Option<(&str, &str)> {
    let digits_end = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits_end == 0 || digits_end > 4 {
        return None;
    }
    let after_digits = trimmed.get(digits_end..)?;
    let rest = after_digits.strip_prefix(". ")?;
    Some((&trimmed[..digits_end + 1], rest))
}

fn parse_inline_spans(text: &str, base: Style) -> Vec<Span<'static>> {
    if text.is_empty() {
        return vec![Span::styled(String::new(), base)];
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut plain = String::new();
    let mut idx = 0usize;

    while idx < text.len() {
        let rest = &text[idx..];

        // Inline code: `...`
        if rest.starts_with('`')
            && let Some(close_rel) = rest[1..].find('`')
            && close_rel > 0
        {
            flush_plain(&mut plain, base, &mut spans);
            let code = &rest[1..1 + close_rel];
            spans.push(Span::styled(code.to_string(), base.fg(Color::Yellow)));
            idx += close_rel + 2;
            continue;
        }

        // Bold: **...**
        if rest.starts_with("**")
            && let Some(close_rel) = rest[2..].find("**")
            && close_rel > 0
        {
            flush_plain(&mut plain, base, &mut spans);
            let inner = &rest[2..2 + close_rel];
            spans.push(Span::styled(
                inner.to_string(),
                base.add_modifier(Modifier::BOLD),
            ));
            idx += close_rel + 4;
            continue;
        }

        // Italic: *...* (single asterisk not followed by space or another `*`)
        if rest.starts_with('*')
            && !rest.starts_with("**")
            && let Some(next_ch) = rest[1..].chars().next()
            && !next_ch.is_whitespace()
            && let Some(close_rel) = find_closing_single_star(&rest[1..])
            && close_rel > 0
        {
            flush_plain(&mut plain, base, &mut spans);
            let inner = &rest[1..1 + close_rel];
            spans.push(Span::styled(
                inner.to_string(),
                base.add_modifier(Modifier::ITALIC),
            ));
            idx += close_rel + 2;
            continue;
        }

        if let Some(ch) = rest.chars().next() {
            plain.push(ch);
            idx += ch.len_utf8();
        } else {
            break;
        }
    }

    flush_plain(&mut plain, base, &mut spans);
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

fn find_closing_single_star(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'*' {
            let prev_is_space = s[..i].chars().next_back().is_some_and(char::is_whitespace);
            let next_is_star = bytes.get(i + 1) == Some(&b'*');
            if !prev_is_space && !next_is_star {
                return Some(i);
            }
        }
    }
    None
}

fn flush_plain(buf: &mut String, style: Style, out: &mut Vec<Span<'static>>) {
    if !buf.is_empty() {
        out.push(Span::styled(std::mem::take(buf), style));
    }
}
