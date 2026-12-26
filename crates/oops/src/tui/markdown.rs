use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// 将已脱敏终端控制字符的助手 Markdown 文本渲染为样式化行，兼容流式未闭合代码块与行内标记。
pub fn render_markdown_lines(text: &str, no_color: bool) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut in_code_fence = false;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_code_fence {
                in_code_fence = true;
                let lang = rest.trim();
                let header = if lang.is_empty() {
                    "─── code ───".to_owned()
                } else {
                    format!("─── {lang} ───")
                };
                out.push(Line::styled(header, fg_style(no_color, Color::DarkGray)));
            } else {
                in_code_fence = false;
                out.push(Line::styled(
                    "────────────",
                    fg_style(no_color, Color::DarkGray),
                ));
            }
            continue;
        }

        if in_code_fence {
            out.push(Line::from(vec![
                Span::styled("│ ", fg_style(no_color, Color::DarkGray)),
                Span::styled(raw_line.to_owned(), fg_style(no_color, Color::Green)),
            ]));
            continue;
        }

        if let Some((level, heading)) = parse_heading(trimmed) {
            let color = match level {
                1 => Color::Cyan,
                2 => Color::Blue,
                _ => Color::Yellow,
            };
            let style = fg_style(no_color, color).add_modifier(Modifier::BOLD);
            out.push(Line::from(parse_inline_spans(heading, style, no_color)));
            continue;
        }

        if let Some(quoted) = trimmed
            .strip_prefix("> ")
            .or_else(|| (trimmed == ">").then_some(""))
        {
            let mut spans = vec![Span::styled("│ ", fg_style(no_color, Color::DarkGray))];
            let quote_style = fg_style(no_color, Color::DarkGray).add_modifier(Modifier::ITALIC);
            spans.extend(parse_inline_spans(quoted, quote_style, no_color));
            out.push(Line::from(spans));
            continue;
        }

        if let Some((indent, marker, body)) = parse_list_item(raw_line) {
            let mut spans = Vec::new();
            if !indent.is_empty() {
                spans.push(Span::raw(indent.to_owned()));
            }
            spans.push(Span::styled(
                marker,
                fg_style(no_color, Color::Cyan).add_modifier(Modifier::BOLD),
            ));
            spans.extend(parse_inline_spans(body, Style::default(), no_color));
            out.push(Line::from(spans));
            continue;
        }

        out.push(Line::from(parse_inline_spans(
            raw_line,
            Style::default(),
            no_color,
        )));
    }

    out
}

fn fg_style(no_color: bool, color: Color) -> Style {
    if no_color {
        Style::default()
    } else {
        Style::default().fg(color)
    }
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = trimmed[hashes..].strip_prefix(' ')?;
    Some((hashes, rest))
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

fn parse_inline_spans(text: &str, base: Style, no_color: bool) -> Vec<Span<'static>> {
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
        // 1. 行内代码 `...`
        if bytes[i] == b'`'
            && let Some(end_rel) = text[i + 1..].find('`')
            && end_rel > 0
        {
            flush_plain(&mut plain, &mut spans);
            let code = &text[i + 1..i + 1 + end_rel];
            let style = base.patch(fg_style(no_color, Color::Yellow));
            spans.push(Span::styled(code.to_owned(), style));
            i += end_rel + 2;
            continue;
        }

        // 2. 粗体 **...**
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

        // 3. 斜体 *...*（避免吞掉未闭合单个星号或空白紧邻）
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_lists_quotes_and_fenced_code_blocks() {
        let md = "# Title\n- item with `code` and **bold**\n> quote\n```rust\nfn main() {}\n```";
        let lines = render_markdown_lines(md, false);

        assert_eq!(lines[0].to_string(), "Title");
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );

        assert_eq!(lines[1].to_string(), "• item with code and bold");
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

        assert_eq!(lines[2].to_string(), "│ quote");
        assert_eq!(lines[3].to_string(), "─── rust ───");
        assert_eq!(lines[4].to_string(), "│ fn main() {}");
        assert_eq!(lines[5].to_string(), "────────────");
    }

    #[test]
    fn tolerates_unclosed_streaming_code_fence_and_utf8_inline_delimiters() {
        let partial = "正在输出 **中文未闭合 `x\n```rust\nlet a = 1;";
        let lines = render_markdown_lines(partial, true);
        assert_eq!(lines[0].to_string(), "正在输出 **中文未闭合 `x");
        assert_eq!(lines[1].to_string(), "─── rust ───");
        assert_eq!(lines[2].to_string(), "│ let a = 1;");
        // no_color=true 时不注入任何前景色。
        for line in &lines {
            for span in &line.spans {
                assert_eq!(span.style.fg, None);
            }
        }
    }
}
