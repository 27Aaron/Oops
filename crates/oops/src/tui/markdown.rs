use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::tui::theme::Theme;

/// 将已脱敏终端控制字符的助手 Markdown 文本渲染为样式化行，兼容流式未闭合代码块与行内标记。
pub fn render_markdown_lines(text: &str, no_color: bool) -> Vec<Line<'static>> {
    let theme = Theme::new(no_color);
    let mut out = Vec::new();
    let mut in_code_fence = false;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_code_fence {
                in_code_fence = true;
                let lang = rest.trim();
                let header = if lang.is_empty() {
                    "╭─ code".to_owned()
                } else {
                    format!("╭─ {lang}")
                };
                out.push(Line::styled(header, theme.muted()));
            } else {
                in_code_fence = false;
                out.push(Line::styled("╰──────────", theme.muted()));
            }
            continue;
        }

        if in_code_fence {
            out.push(Line::from(vec![
                Span::styled("│ ", theme.muted()),
                Span::raw(raw_line.to_owned()),
            ]));
            continue;
        }

        if is_horizontal_rule(trimmed) {
            out.push(Line::styled("────────────────────────", theme.rule()));
            continue;
        }

        if let Some((level, heading)) = parse_heading(trimmed) {
            let style = match level {
                1 => theme.fg(Color::Cyan).add_modifier(Modifier::BOLD),
                2 => theme.fg(Color::Blue).add_modifier(Modifier::BOLD),
                _ => Style::default().add_modifier(Modifier::BOLD),
            };
            out.push(Line::from(parse_inline_spans(heading, style, theme)));
            continue;
        }

        if let Some(quoted) = trimmed
            .strip_prefix("> ")
            .or_else(|| (trimmed == ">").then_some(""))
        {
            let mut spans = vec![Span::styled("┃ ", theme.muted())];
            let quote_style = theme.muted().add_modifier(Modifier::ITALIC);
            spans.extend(parse_inline_spans(quoted, quote_style, theme));
            out.push(Line::from(spans));
            continue;
        }

        if let Some(table_line) = render_table_row(trimmed, theme) {
            out.push(table_line);
            continue;
        }

        if let Some((indent, checked, body)) = parse_task_item(raw_line) {
            let mut spans = Vec::new();
            if !indent.is_empty() {
                spans.push(Span::raw(indent.to_owned()));
            }
            if checked {
                spans.push(Span::styled("✓ ", theme.todo_completed()));
                spans.extend(parse_inline_spans(body, theme.muted(), theme));
            } else {
                spans.push(Span::styled("○ ", theme.muted()));
                spans.extend(parse_inline_spans(body, Style::default(), theme));
            }
            out.push(Line::from(spans));
            continue;
        }

        if let Some((indent, marker, body)) = parse_list_item(raw_line) {
            let mut spans = Vec::new();
            if !indent.is_empty() {
                spans.push(Span::raw(indent.to_owned()));
            }
            spans.push(Span::styled(marker, theme.accent_bold()));
            spans.extend(parse_inline_spans(body, Style::default(), theme));
            out.push(Line::from(spans));
            continue;
        }

        out.push(Line::from(parse_inline_spans(
            raw_line,
            Style::default(),
            theme,
        )));
    }

    out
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
    let rest = trimmed[hashes..].strip_prefix(' ')?;
    Some((hashes, rest))
}

fn parse_task_item(line: &str) -> Option<(&str, bool, &str)> {
    let indent_len = line.len() - line.trim_start_matches(' ').len();
    let indent = &line[..indent_len];
    let rest = &line[indent_len..];
    if let Some(body) = rest
        .strip_prefix("- [x] ")
        .or_else(|| rest.strip_prefix("- [X] "))
        .or_else(|| rest.strip_prefix("* [x] "))
        .or_else(|| rest.strip_prefix("* [X] "))
    {
        return Some((indent, true, body));
    }
    if let Some(body) = rest
        .strip_prefix("- [ ] ")
        .or_else(|| rest.strip_prefix("* [ ] "))
    {
        return Some((indent, false, body));
    }
    None
}

fn parse_list_item(line: &str) -> Option<(&str, String, &str)> {
    let indent_len = line.len() - line.trim_start_matches(' ').len();
    let indent = &line[..indent_len];
    let rest = &line[indent_len..];

    if let Some(body) = rest.strip_prefix("- ").or_else(|| rest.strip_prefix("* ")) {
        return Some((indent, "• ".to_owned(), body));
    }

    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len > 0 && digits_len <= 4 {
        let after = &rest[digits_len..];
        if let Some(body) = after.strip_prefix(". ") {
            return Some((indent, format!("{}. ", &rest[..digits_len]), body));
        }
    }

    None
}

fn render_table_row(trimmed: &str, theme: Theme) -> Option<Line<'static>> {
    if !trimmed.starts_with('|') || !trimmed.ends_with('|') || trimmed.len() < 3 {
        return None;
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let cells: Vec<&str> = inner.split('|').map(str::trim).collect();
    if cells.is_empty() {
        return None;
    }

    let is_divider = cells.iter().all(|cell| {
        let stripped = cell.trim_matches(':');
        !stripped.is_empty() && stripped.chars().all(|c| c == '-')
    });
    if is_divider {
        return Some(Line::styled("────────────────────────", theme.rule()));
    }

    let mut spans = Vec::new();
    for (idx, cell) in cells.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" │ ", theme.muted()));
        }
        spans.extend(parse_inline_spans(cell, Style::default(), theme));
    }
    Some(Line::from(spans))
}

fn parse_inline_spans(text: &str, base: Style, theme: Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut plain = String::new();
    let bytes = text.as_bytes();
    let mut i = 0;

    let flush_plain = |plain: &mut String, spans: &mut Vec<Span<'static>>| {
        if !plain.is_empty() {
            spans.push(Span::styled(std::mem::take(plain), base));
        }
    };

    while i < bytes.len() {
        if bytes[i] == b'`'
            && let Some(end_rel) = text[i + 1..].find('`')
            && end_rel > 0
        {
            flush_plain(&mut plain, &mut spans);
            let code = &text[i + 1..i + 1 + end_rel];
            let style = base.patch(theme.fg(Color::Yellow));
            spans.push(Span::styled(code.to_owned(), style));
            i += end_rel + 2;
            continue;
        }

        if bytes[i] == b'['
            && let Some((label, url, consumed)) = parse_markdown_link(&text[i..])
        {
            flush_plain(&mut plain, &mut spans);
            spans.push(Span::styled(
                label.to_owned(),
                base.patch(theme.accent())
                    .add_modifier(Modifier::UNDERLINED),
            ));
            spans.push(Span::styled(format!(" ({url})"), theme.muted()));
            i += consumed;
            continue;
        }

        if bytes[i..].starts_with(b"**")
            && let Some(end_rel) = text[i + 2..].find("**")
            && end_rel > 0
        {
            flush_plain(&mut plain, &mut spans);
            let bold = &text[i + 2..i + 2 + end_rel];
            spans.push(Span::styled(
                bold.to_owned(),
                base.add_modifier(Modifier::BOLD),
            ));
            i += end_rel + 4;
            continue;
        }

        if bytes[i..].starts_with(b"~~")
            && let Some(end_rel) = text[i + 2..].find("~~")
            && end_rel > 0
        {
            flush_plain(&mut plain, &mut spans);
            let struck = &text[i + 2..i + 2 + end_rel];
            spans.push(Span::styled(
                struck.to_owned(),
                base.patch(theme.muted())
                    .add_modifier(Modifier::CROSSED_OUT),
            ));
            i += end_rel + 4;
            continue;
        }

        if bytes[i] == b'*'
            && !bytes[i..].starts_with(b"**")
            && let Some(end_rel) = text[i + 1..].find('*')
            && end_rel > 0
            && !text[i + 1..].starts_with(' ')
            && !text[i + 1..i + 1 + end_rel].ends_with(' ')
        {
            flush_plain(&mut plain, &mut spans);
            let italic = &text[i + 1..i + 1 + end_rel];
            spans.push(Span::styled(
                italic.to_owned(),
                base.add_modifier(Modifier::ITALIC),
            ));
            i += end_rel + 2;
            continue;
        }

        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        plain.push(ch);
        i += ch.len_utf8();
    }

    flush_plain(&mut plain, &mut spans);
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

fn parse_markdown_link(input: &str) -> Option<(&str, &str, usize)> {
    let rest = input.strip_prefix('[')?;
    let label_end = rest.find("](")?;
    if label_end == 0 {
        return None;
    }
    let label = &rest[..label_end];
    if label.contains('[') || label.contains(']') {
        return None;
    }
    let url_start = label_end + 2;
    let url_rel_end = rest[url_start..].find(')')?;
    if url_rel_end == 0 {
        return None;
    }
    let url = &rest[url_start..url_start + url_rel_end];
    if url.contains(char::is_whitespace) {
        return None;
    }
    Some((label, url, 1 + url_start + url_rel_end + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_lists_tasks_links_tables_and_fenced_code_blocks() {
        let md = concat!(
            "# Title\n",
            "- item with `code`, **bold**, ~~old~~, [docs](https://example.com)\n",
            "- [x] done\n",
            "- [ ] todo\n",
            "> quote\n",
            "---\n",
            "| Col A | Col B |\n",
            "| --- | --- |\n",
            "| 1 | 2 |\n",
            "```rust\n",
            "fn main() {}\n",
            "```"
        );
        let lines = render_markdown_lines(md, false);

        assert_eq!(lines[0].to_string(), "Title");
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );

        assert_eq!(
            lines[1].to_string(),
            "• item with code, bold, old, docs (https://example.com)"
        );
        assert!(
            lines[1]
                .spans
                .iter()
                .any(|s| s.content == "code" && s.style.fg == Some(Color::Yellow))
        );
        assert!(
            lines[1]
                .spans
                .iter()
                .any(|s| s.content == "bold" && s.style.add_modifier.contains(Modifier::BOLD))
        );
        assert!(lines[1].spans.iter().any(|s| {
            s.content == "old" && s.style.add_modifier.contains(Modifier::CROSSED_OUT)
        }));
        assert!(lines[1].spans.iter().any(|s| {
            s.content == "docs" && s.style.add_modifier.contains(Modifier::UNDERLINED)
        }));

        assert_eq!(lines[2].to_string(), "✓ done");
        assert_eq!(lines[3].to_string(), "○ todo");
        assert_eq!(lines[4].to_string(), "┃ quote");
        assert!(lines[5].to_string().contains("────"));
        assert_eq!(lines[6].to_string(), "Col A │ Col B");
        assert!(lines[7].to_string().contains("────"));
        assert_eq!(lines[8].to_string(), "1 │ 2");
        assert_eq!(lines[9].to_string(), "╭─ rust");
        assert_eq!(lines[10].to_string(), "│ fn main() {}");
        assert_eq!(lines[11].to_string(), "╰──────────");
    }

    #[test]
    fn tolerates_unclosed_streaming_code_fence_and_utf8_inline_delimiters() {
        let partial = "正在输出 **中文未闭合 `x [link](unclosed\n```rust\nlet a = 1;";
        let lines = render_markdown_lines(partial, true);
        assert_eq!(
            lines[0].to_string(),
            "正在输出 **中文未闭合 `x [link](unclosed"
        );
        assert_eq!(lines[1].to_string(), "╭─ rust");
        assert_eq!(lines[2].to_string(), "│ let a = 1;");
        for line in &lines {
            for span in &line.spans {
                assert_eq!(span.style.fg, None);
                assert_eq!(span.style.bg, None);
            }
        }
    }
}
